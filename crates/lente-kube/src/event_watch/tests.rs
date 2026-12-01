use std::{collections::VecDeque, convert::Infallible, future, time::Duration};

use http::{Method, Response, StatusCode};
use http_body_util::{Either, Full, channel::Channel};
use hyper::body::Bytes;
use kube::client::Body;
use serde_json::{Value, json};
use tower::service_fn;

use super::*;

type TestBody = Either<Full<Bytes>, Channel<Bytes>>;
const NS_PATH: &str = "/api/v1/namespaces/team/events";
const ALL_PATH: &str = "/api/v1/events";

fn fixture(
    path: &'static str,
    responses: impl IntoIterator<Item = (String, StatusCode, TestBody)>,
) -> Client {
    let mut responses = VecDeque::from_iter(responses);
    Client::new(
        service_fn(move |request: http::Request<Body>| {
            let (query, status, body) = responses.pop_front().expect("unexpected request");
            assert_eq!(request.method(), Method::GET);
            assert_eq!(request.uri().path(), path);
            assert_eq!(request.uri().query(), Some(query.as_str()));
            future::ready(Ok::<_, Infallible>(
                Response::builder().status(status).body(body).unwrap(),
            ))
        }),
        "team",
    )
}

fn event(namespace: &str, uid: &str, version: &str, message: &str) -> Value {
    json!({"apiVersion":"v1","kind":"Event",
        "metadata":{"name":"same","namespace":namespace,"uid":uid,"resourceVersion":version},
        "involvedObject":{"name":"pod","kind":"Pod"},"message":message})
}

fn list(
    query: &str,
    version: &str,
    token: Option<&str>,
    items: Vec<Value>,
) -> (String, StatusCode, TestBody) {
    let body = json!({"apiVersion":"v1","kind":"EventList","items":items,
        "metadata":{"resourceVersion":version,"continue":token}});
    (
        query.into(),
        StatusCode::OK,
        Either::Left(Full::new(body.to_string().into())),
    )
}

fn stream_query(version: &str) -> String {
    format!("&watch=true&timeoutSeconds=30&allowWatchBookmarks=true&resourceVersion={version}")
}

fn update(kind: &str, object: Value) -> Bytes {
    format!("{}\n", json!({"type":kind,"object":object})).into()
}

async fn observed(
    receiver: &mut watch::Receiver<EventWatchState>,
    predicate: impl FnMut(&EventWatchState) -> bool,
) -> EventWatchState {
    tokio::time::timeout(Duration::from_secs(4), receiver.wait_for(predicate))
        .await
        .unwrap()
        .unwrap()
        .clone()
}

#[tokio::test(start_paused = true)]
async fn watches_from_the_complete_seed_resumes_bookmarks_and_relists_on_expiry() {
    let (mut stream, body) = Channel::new(2);
    let (mut expired, expired_body) = Channel::new(1);
    let (mut last, last_body) = Channel::new(1);
    let client = fixture(
        ALL_PATH,
        [
            list(
                "&limit=500",
                "20",
                Some("next"),
                vec![event("team", "old", "18", "old")],
            ),
            list(
                "&limit=500&continue=next",
                "20",
                None,
                vec![event("other", "other", "19", "other")],
            ),
            (stream_query("20"), StatusCode::OK, Either::Right(body)),
            (
                stream_query("24"),
                StatusCode::GONE,
                Either::Left(Full::new(Bytes::new())),
            ),
            list("&limit=500", "30", None, vec![]),
            (
                stream_query("30"),
                StatusCode::OK,
                Either::Right(expired_body),
            ),
            list(
                "&limit=500",
                "40",
                None,
                vec![event("team", "fresh", "40", "fresh")],
            ),
            (stream_query("40"), StatusCode::OK, Either::Right(last_body)),
        ],
    );
    let (send, mut receive) = watch::channel(EventWatchState::default());
    let task = tokio::spawn(async move { watch_with_client(&client, true, send).await });
    let initial = observed(&mut receive, |state| state.live).await;
    assert_eq!(initial.rows.as_ref().unwrap().len(), 2);
    stream
        .send_data(update("MODIFIED", event("team", "old", "21", "modified")))
        .await
        .unwrap();
    observed(&mut receive, |state| {
        state
            .rows
            .as_ref()
            .unwrap()
            .iter()
            .any(|row| row.message == "modified")
    })
    .await;
    stream
        .send_data(update("ADDED", event("team", "new", "22", "replacement")))
        .await
        .unwrap();
    stream
        .send_data(update("DELETED", event("team", "old", "23", "old")))
        .await
        .unwrap();
    stream
        .send_data(update(
            "BOOKMARK",
            json!({"apiVersion":"v1","kind":"Event","metadata":{"resourceVersion":"24"}}),
        ))
        .await
        .unwrap();
    drop(stream);
    let stale = observed(&mut receive, |state| !state.live && state.stale.is_some()).await;
    assert!(stale.stale_revision > 0);
    let rows = stale.rows.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.message == "replacement"));
    observed(&mut receive, |state| {
        state.live && state.rows.as_ref().unwrap().is_empty()
    })
    .await;
    expired
        .send_data(update("ERROR", json!({"code":410,"reason":"Expired"})))
        .await
        .unwrap();
    observed(&mut receive, |state| {
        state.live
            && state
                .rows
                .as_ref()
                .is_some_and(|rows| rows.iter().any(|row| row.message == "fresh"))
    })
    .await;
    drop(receive);
    task.await.unwrap().unwrap();
    assert!(last.send_data(Bytes::from_static(b"closed")).await.is_err());
}

#[tokio::test]
async fn namespaced_watch_denial_keeps_the_seed_without_widening_scope() {
    let client = fixture(
        NS_PATH,
        [
            list(
                "&limit=500",
                "20",
                None,
                vec![event("team", "uid", "19", "seed")],
            ),
            (
                stream_query("20"),
                StatusCode::FORBIDDEN,
                Either::Left(Full::new(Bytes::from_static(b"private body"))),
            ),
        ],
    );
    let (send, receive) = watch::channel(EventWatchState::default());
    assert!(matches!(
        watch_with_client(&client, false, send).await,
        Err(EventWatchError::Forbidden)
    ));
    assert!(!receive.borrow().live);
    assert_eq!(receive.borrow().rows.as_ref().unwrap()[0].message, "seed");
}

#[tokio::test]
async fn rejects_malformed_foreign_and_oversized_stream_data() {
    for body in [
        Bytes::from_static(b"{bad}\n"),
        update("ADDED", event("other", "foreign", "21", "outside scope")),
        Bytes::from(vec![b'x'; watch_stream::MAX_EVENT_BYTES + 1]),
    ] {
        let client = fixture(
            NS_PATH,
            [
                list(
                    "&limit=500",
                    "20",
                    None,
                    vec![event("team", "uid", "19", "seed")],
                ),
                (
                    stream_query("20"),
                    StatusCode::OK,
                    Either::Left(Full::new(body)),
                ),
            ],
        );
        let (send, receive) = watch::channel(EventWatchState::default());
        assert!(matches!(
            watch_with_client(&client, false, send).await,
            Err(EventWatchError::InvalidUpdate | EventWatchError::Limit)
        ));
        assert_eq!(receive.borrow().rows.as_ref().unwrap()[0].message, "seed");
    }
}

#[test]
fn enforces_cache_count_and_bytes_on_stream_updates() {
    let mut cache = Cache::default();
    for index in 0..MAX_ITEMS {
        let mut row = event("team", "uid", "20", "");
        row["metadata"]["name"] = json!(format!("event-{index}"));
        cache
            .apply(
                serde_json::from_value(row).unwrap(),
                Change::Seed,
                Some("team"),
            )
            .unwrap();
    }
    let extra = serde_json::from_value(event("team", "extra", "21", "extra")).unwrap();
    assert!(matches!(
        cache.apply(extra, Change::Add, Some("team")),
        Err(EventWatchError::Limit)
    ));
    let large = serde_json::from_value(event(
        "team",
        "large",
        "21",
        &"x".repeat(MAX_RESPONSE_BYTES),
    ))
    .unwrap();
    assert!(matches!(
        cache.apply(large, Change::Add, None),
        Err(EventWatchError::Limit)
    ));
    assert_eq!(cache.entries.len(), MAX_ITEMS as usize);
}
