use std::{collections::VecDeque, convert::Infallible, future, time::Duration};

use http::{Method, Response, StatusCode};
use http_body_util::{Either, Full, channel::Channel};
use hyper::body::Bytes;
use kube::{
    client::Body,
    core::GroupVersionKind,
    discovery::{ApiResource, Scope},
};
use serde_json::{Value, json};
use tower::service_fn;

use super::*;

const PATH: &str = "/apis/example.net/v1/namespaces/team/widgets";
const QUERY: &str = "&limit=500";
type FixtureBody = Either<Full<Bytes>, Channel<Bytes>>;

fn fixture(
    path: &'static str,
    responses: impl IntoIterator<Item = (String, StatusCode, FixtureBody)>,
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

fn descriptor() -> DiscoveredResource {
    DiscoveredResource {
        api: ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk("example.net", "v1", "Widget"),
            "widgets",
        ),
        scope: Scope::Namespaced,
        read_verbs: vec![verbs::LIST, verbs::WATCH],
    }
}

fn object(name: &str, uid: &str, version: &str) -> Value {
    json!({"apiVersion":"example.net/v1", "kind":"Widget",
        "metadata":{"name":name,"uid":uid,"resourceVersion":version,"namespace":"team"},
        "spec":{"private":"fixture-private-spec"}})
}

fn list(version: &str, token: Option<&str>, items: Vec<Value>) -> FixtureBody {
    payload(json!({"apiVersion":"example.net/v1","kind":"WidgetList",
        "metadata":{"resourceVersion":version,"continue":token},"items":items}))
}

fn payload(value: Value) -> FixtureBody {
    Either::Left(Full::new(value.to_string().into()))
}

fn event(kind: &str, object: Value) -> Bytes {
    format!("{}\n", json!({"type":kind,"object":object})).into()
}

fn watch_query(version: &str) -> String {
    format!("&watch=true&timeoutSeconds=30&allowWatchBookmarks=true&resourceVersion={version}")
}

async fn observed(
    receiver: &mut watch::Receiver<ObjectWatchState>,
    predicate: impl FnMut(&ObjectWatchState) -> bool,
) -> ObjectWatchState {
    tokio::time::timeout(Duration::from_secs(4), receiver.wait_for(predicate))
        .await
        .expect("timed out")
        .expect("stopped early")
        .clone()
}

#[tokio::test(start_paused = true)]
async fn paginates_replaces_by_uid_resumes_from_bookmark_and_relists_on_expiry() {
    let (mut first, body) = Channel::new(2);
    let (mut expired, expired_body) = Channel::new(1);
    let (mut last, final_body) = Channel::new(1);
    let client = fixture(
        PATH,
        [
            (
                QUERY.into(),
                StatusCode::OK,
                list("20", Some("next"), vec![object("alpha", "old", "18")]),
            ),
            (
                format!("{QUERY}&continue=next"),
                StatusCode::OK,
                list("20", None, vec![object("beta", "beta", "19")]),
            ),
            (watch_query("20"), StatusCode::OK, Either::Right(body)),
            (
                watch_query("24"),
                StatusCode::GONE,
                payload(json!({"message":"fixture-private-message"})),
            ),
            (
                QUERY.into(),
                StatusCode::OK,
                list("30", None, vec![object("fresh", "fresh", "30")]),
            ),
            (
                watch_query("30"),
                StatusCode::OK,
                Either::Right(expired_body),
            ),
            (QUERY.into(), StatusCode::OK, list("40", None, vec![])),
            (watch_query("40"), StatusCode::OK, Either::Right(final_body)),
        ],
    );
    let (updates, mut receiver) = watch::channel(ObjectWatchState::default());
    let task =
        tokio::spawn(async move { watch_with_client(&client, &descriptor(), updates).await });
    let state = observed(&mut receiver, |state| {
        matches!(state.status, ObjectWatchStatus::Live)
    })
    .await;
    let initial = state.objects.unwrap();
    assert_eq!(initial.len(), 2);
    assert_eq!(initial[0].uid.as_deref(), Some("old"));
    assert_eq!(initial[1].name, "beta");

    let replaced = event("ADDED", object("alpha", "new", "21"));
    first.send_data(replaced.slice(..18)).await.unwrap();
    first.send_data(replaced.slice(18..)).await.unwrap();
    observed(&mut receiver, |state| {
        state.objects.as_ref().unwrap()[0].uid.as_deref() == Some("new")
    })
    .await;
    first
        .send_data(event("DELETED", object("alpha", "old", "22")))
        .await
        .unwrap();
    first
        .send_data(event("MODIFIED", object("alpha", "new", "23")))
        .await
        .unwrap();
    first
        .send_data(event(
            "BOOKMARK",
            json!({"apiVersion":"example.net/v1","kind":"Widget",
        "metadata":{"resourceVersion":"24"}}),
        ))
        .await
        .unwrap();
    first
        .send_data(Bytes::from_static(br#"{"type":"ADDED","object":"partial"#))
        .await
        .unwrap();
    drop(first);

    let state = observed(&mut receiver, |state| {
        matches!(&state.status,
        ObjectWatchStatus::Stale(error) if matches!(error.as_ref(), ObjectWatchError::Disconnected))
    })
    .await;
    let rows = state.objects.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].uid.as_deref(), Some("new"));
    let state = observed(&mut receiver, |state| {
        matches!(&state.status,
        ObjectWatchStatus::Stale(error) if matches!(error.as_ref(), ObjectWatchError::Expired))
    })
    .await;
    assert_eq!(state.objects.unwrap()[0].uid.as_deref(), Some("new"));
    observed(&mut receiver, |state| {
        matches!(state.status, ObjectWatchStatus::Live)
            && state.objects.as_ref().unwrap()[0].name == "fresh"
    })
    .await;
    expired
        .send_data(event(
            "ERROR",
            json!({"code":410,"message":"fixture-private-status"}),
        ))
        .await
        .unwrap();
    observed(&mut receiver, |state| {
        matches!(state.status, ObjectWatchStatus::Live)
            && state.objects.as_ref().unwrap().is_empty()
    })
    .await;
    drop(receiver);
    task.await.unwrap().unwrap();
    assert!(last.send_data(Bytes::from_static(b"closed")).await.is_err());
}

#[tokio::test]
async fn reports_watch_denial_with_a_usable_cluster_scoped_snapshot() {
    let client = fixture(
        "/apis/example.net/v1/widgets",
        [
            (
                QUERY.into(),
                StatusCode::OK,
                list(
                    "20",
                    None,
                    vec![json!({"metadata":{"name":"global", "uid":"uid"}})],
                ),
            ),
            (
                watch_query("20"),
                StatusCode::FORBIDDEN,
                payload(json!({"message":"fixture-private-status"})),
            ),
        ],
    );
    let mut resource = descriptor();
    resource.scope = Scope::Cluster;
    let (updates, receiver) = watch::channel(ObjectWatchState::default());
    let error = watch_with_client(&client, &resource, updates)
        .await
        .unwrap_err();
    assert!(matches!(error.as_ref(), ObjectWatchError::Forbidden));
    let state = receiver.borrow();
    assert!(
        matches!(&state.status, ObjectWatchStatus::Failed(error) if matches!(error.as_ref(), ObjectWatchError::Forbidden))
    );
    assert_eq!(state.objects.as_ref().unwrap()[0].name, "global");
    assert!(state.objects.as_ref().unwrap()[0].namespace.is_none());
    assert!(!format!("{state:?}").contains("fixture-private"));
}

#[tokio::test]
async fn rejects_blocked_descriptors_before_any_request() {
    let client = fixture(PATH, []);
    let mut secret = descriptor();
    secret.api =
        ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("", "v1", "Secret"), "secrets");
    let mut subresource = descriptor();
    subresource.api.plural = "widgets/status".into();
    let mut list_only = descriptor();
    list_only.read_verbs = vec![verbs::LIST];
    let mut watch_only = descriptor();
    watch_only.read_verbs = vec![verbs::WATCH];
    for resource in [secret, subresource, list_only, watch_only] {
        let (updates, _receiver) = watch::channel(ObjectWatchState::default());
        let error = watch_with_client(&client, &resource, updates)
            .await
            .unwrap_err();
        assert!(matches!(
            error.as_ref(),
            ObjectWatchError::Snapshot(
                GenericResourceError::SecretExcluded
                    | GenericResourceError::InvalidDescriptor
                    | GenericResourceError::UnsupportedVerb(_)
            )
        ));
    }
}

#[tokio::test]
async fn rejects_missing_or_inconsistent_snapshot_versions_without_opening_watch() {
    for responses in [
        vec![(QUERY.into(), StatusCode::OK, list("", None, vec![]))],
        vec![
            (
                QUERY.into(),
                StatusCode::OK,
                list("20", Some("next"), vec![]),
            ),
            (
                format!("{QUERY}&continue=next"),
                StatusCode::OK,
                list("21", None, vec![]),
            ),
        ],
        vec![(
            QUERY.into(),
            StatusCode::OK,
            list(
                "20",
                None,
                vec![json!({"metadata":{"name":"no-uid","namespace":"team"}})],
            ),
        )],
    ] {
        let client = fixture(PATH, responses);
        let (updates, receiver) = watch::channel(ObjectWatchState::default());
        let error = watch_with_client(&client, &descriptor(), updates)
            .await
            .unwrap_err();
        assert!(matches!(
            error.as_ref(),
            ObjectWatchError::InvalidResponse
                | ObjectWatchError::Snapshot(GenericResourceError::InvalidResponse)
        ));
        assert!(receiver.borrow().objects.is_none());
    }
}

#[test]
fn rejects_foreign_events_and_versions_before_changing_snapshot() {
    let (updates, receiver) = watch::channel(ObjectWatchState::default());
    let mut cache = Cache::default();
    for (field, value) in [
        ("apiVersion", json!("example.net/v2")),
        ("kind", json!("Secret")),
        (
            "metadata",
            json!({"name":"wrong","namespace":"other","uid":"uid","resourceVersion":"21"}),
        ),
        (
            "metadata",
            json!({"name":"wrong","namespace":"team","uid":"uid","resourceVersion":" 21"}),
        ),
    ] {
        let mut item = object("alpha", "old", "21");
        item[field] = value;
        assert!(matches!(
            apply_event(
                &event("ADDED", item),
                &descriptor(),
                Some("team"),
                false,
                &mut cache,
                &updates
            ),
            Err(ObjectWatchError::InvalidResponse)
        ));
    }
    assert!(receiver.borrow().objects.is_none());
    assert!(cache.version.is_none());
}

#[test]
fn bounds_cache_growth_and_allows_replacement_at_the_object_limit() {
    let mut cache = Cache::default();
    let row = |name: String, uid: &str| GenericObjectSummary {
        name,
        namespace: None,
        uid: Some(uid.into()),
    };
    let meta = || super::ObjectDisplayMeta::default();
    for index in 0..MAX_TOTAL_ITEMS {
        assert!(
            cache
                .apply(Change::Added, row(format!("object-{index}"), "old"), meta())
                .unwrap()
        );
    }
    let bytes = cache.metadata_bytes;
    assert!(matches!(
        cache.apply(Change::Added, row("overflow".into(), "new"), meta()),
        Err(ObjectWatchError::SnapshotTooLarge)
    ));
    assert!(
        cache
            .apply(Change::Added, row("object-0".into(), "replacement"), meta())
            .unwrap()
    );
    assert!(
        !cache
            .apply(Change::Deleted, row("object-0".into(), "old"), meta())
            .unwrap()
    );
    assert!(matches!(
        cache.apply(Change::Modified, row("object-0".into(), "old"), meta()),
        Err(ObjectWatchError::Expired)
    ));
    assert_eq!(
        cache.metadata_bytes,
        bytes + "replacement".len() - "old".len()
    );
    assert!(
        cache
            .apply(
                Change::Deleted,
                row("object-0".into(), "replacement"),
                meta(),
            )
            .unwrap()
    );

    let too_large = row("too-large".into(), &"x".repeat(MAX_METADATA_BYTES));
    assert!(matches!(
        cache.apply(Change::Added, too_large, meta()),
        Err(ObjectWatchError::SnapshotTooLarge)
    ));
}
