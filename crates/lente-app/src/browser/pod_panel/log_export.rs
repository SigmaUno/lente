use std::{
    io::{self, Write},
    path::Path,
};

use gpui_kit::component::alert::Alert;
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{super::file_export, Details, PodPanel};

#[derive(Default)]
pub(super) struct LogExport {
    pub(super) task: Option<Task<()>>,
    notice: Option<Result<usize, &'static str>>,
}

impl LogExport {
    pub(super) fn notice(&self) -> Option<AnyElement> {
        self.notice.map(|result| match result {
            Ok(lines) => Alert::info(
                "log-export-saved",
                format!("Log file saved. {lines} lines exported."),
            )
            .into_any_element(),
            Err(error) => Alert::error("log-export-failed", error)
                .title("Could not export pod logs")
                .into_any_element(),
        })
    }
}

impl PodPanel {
    pub(super) fn export_logs(&mut self, cx: &mut Context<Self>) {
        if self.log_export.task.is_some() {
            return;
        }
        let Details::Ready { uid, .. } = &self.details else {
            return;
        };
        let filter = self.log_filter.read(cx).value();
        let lines = self.logs.filtered(filter.as_str());
        if lines.is_empty() {
            return;
        }
        let snapshot = Snapshot {
            context: self.access.context_name().into(),
            namespace: self.access.namespace_name().into(),
            pod: self.target.name.clone(),
            uid: uid.clone(),
            containers: self
                .multiple
                .clone()
                .unwrap_or_else(|| self.container.iter().cloned().collect()),
            previous: self.multiple.is_none() && self.previous,
            filter,
            trimmed: self.logs.trimmed,
            lines,
        };

        let name = format!("{}-logs.txt", snapshot.pod);
        let saving = file_export::pick_new(cx, &name, move |path| {
            snapshot.save_new(path)?;
            Ok(snapshot.lines.len())
        });
        self.log_export.notice = None;
        self.log_export.task = Some(cx.spawn(async move |this, cx| {
            let notice = saving.await;
            let _ = this.update(cx, |this, cx| {
                this.log_export.task = None;
                this.log_export.notice = notice;
                cx.notify();
            });
        }));
        cx.notify();
    }
}

struct Snapshot {
    context: String,
    namespace: String,
    pod: String,
    uid: String,
    containers: Vec<String>,
    previous: bool,
    filter: SharedString,
    trimmed: bool,
    lines: Vec<SharedString>,
}

impl Snapshot {
    fn save_new(&self, path: &Path) -> io::Result<()> {
        file_export::save_new(path, |file| {
            let mut writer = io::BufWriter::new(file);
            writeln!(writer, "Context: {:?}", self.context)?;
            writeln!(writer, "Namespace: {:?}", self.namespace)?;
            writeln!(writer, "Pod: {:?} (UID {:?})", self.pod, self.uid)?;
            writeln!(writer, "Containers: {:?}", self.containers)?;
            writeln!(
                writer,
                "Logs: {}",
                if self.previous { "Previous" } else { "Current" }
            )?;
            writeln!(writer, "Filter: {:?}", self.filter.as_str())?;
            writeln!(
                writer,
                "Scrollback truncated: {}",
                if self.trimmed { "Yes" } else { "No" }
            )?;
            writeln!(writer)?;
            for line in &self.lines {
                writeln!(writer, "{}", line.as_str())?;
            }
            writer.flush()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Snapshot;
    use crate::browser::pod_panel::{LOG_LINE_BYTES, Scrollback};
    use lente_kube::ollama::LogEvidenceRedactor;
    use std::io::ErrorKind;

    #[test]
    fn saves_a_frozen_filtered_scrollback_with_source_labels_without_overwriting() {
        let mut scrollback = Scrollback::default();
        scrollback.append(
            &mut vec!["hit one".into(), "ignored".into()],
            &"main".into(),
            true,
            "hit",
            &mut LogEvidenceRedactor::default(),
        );
        scrollback.append(
            &mut vec!["hit two".into(), "x".repeat(LOG_LINE_BYTES)],
            &"sidecar".into(),
            true,
            "hit",
            &mut LogEvidenceRedactor::default(),
        );
        assert!(scrollback.filtered("absent").is_empty());
        let snapshot = Snapshot {
            context: "fixture".into(),
            namespace: "ns".into(),
            pod: "example".into(),
            uid: "example-uid".into(),
            containers: vec!["main".into(), "sidecar".into()],
            previous: false,
            filter: "hit".into(),
            trimmed: scrollback.trimmed,
            lines: scrollback.filtered("hit"),
        };
        scrollback.append(
            &mut vec!["hit after picker".into()],
            &"main".into(),
            true,
            "hit",
            &mut LogEvidenceRedactor::default(),
        );

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("logs.txt");
        snapshot.save_new(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved,
            concat!(
                "Context: \"fixture\"\n",
                "Namespace: \"ns\"\n",
                "Pod: \"example\" (UID \"example-uid\")\n",
                "Containers: [\"main\", \"sidecar\"]\n",
                "Logs: Current\n",
                "Filter: \"hit\"\n",
                "Scrollback truncated: Yes\n\n",
                "[main] hit one\n",
                "[sidecar] hit two\n",
            )
        );
        let previous = Snapshot {
            previous: true,
            lines: vec!["hit from previous".into()],
            ..snapshot
        };
        assert_eq!(
            previous.save_new(&path).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        let previous_path = directory.path().join("previous.txt");
        previous.save_new(&previous_path).unwrap();
        let saved = std::fs::read_to_string(previous_path).unwrap();
        assert!(saved.contains("Logs: Previous\n"));
        assert!(saved.ends_with("\n\nhit from previous\n"));
    }
}
