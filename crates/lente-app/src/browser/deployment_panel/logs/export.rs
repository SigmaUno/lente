use std::{
    io::{self, Write},
    path::Path,
};

use gpui_kit::component::alert::Alert;
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::deployment_logs::DeploymentLogSource;

use super::{DeploymentLogs, DeploymentPanel, DeploymentSelection, source_limit_notice};
use crate::browser::file_export;

type Notice = Result<(), &'static str>;

#[derive(Default)]
pub(super) struct LogExport {
    revision: u64,
    task: Option<Task<()>>,
    notice: Option<Notice>,
}

impl LogExport {
    pub(super) fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.task = None;
        self.notice = None;
    }

    fn finish(&mut self, revision: u64, notice: Option<Notice>) -> bool {
        if self.revision != revision {
            return false;
        }
        self.clear();
        self.notice = notice;
        true
    }

    pub(super) fn notice(&self) -> Option<AnyElement> {
        self.notice.map(|notice| match notice {
            Ok(()) => Alert::info("deployment-log-export-saved", "Deployment log file saved.")
                .into_any_element(),
            Err(error) => Alert::error("deployment-log-export-failed", error)
                .title("Could not export Deployment logs")
                .into_any_element(),
        })
    }
}

impl DeploymentPanel {
    pub(super) fn export_logs(&mut self, revision: u64, cx: &mut Context<Self>) {
        if !self.logs_current(revision) || !self.logs.can_export() {
            return;
        }
        let Some(frozen) = self.logs.freeze_export(cx) else {
            return;
        };
        let name = format!("{}-deployment-logs.txt", frozen.deployment.name);
        let saving = file_export::pick_new(cx, &name, move |path| frozen.save_new(path));
        self.logs.export.clear();
        let revision = self.logs.export.revision;
        self.logs.export.task = Some(cx.spawn(async move |this, cx| {
            let notice = saving.await;
            let _ = this.update(cx, |this, cx| {
                if this.logs.export.finish(revision, notice) {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

impl DeploymentLogs {
    pub(super) fn can_export(&self) -> bool {
        self.export.task.is_none()
            && if self.show_live {
                self.live.as_ref().is_some_and(|live| live.has_output())
            } else {
                matches!(self.snapshots, Some(Ok(_)))
            }
    }

    fn freeze_export(&self, cx: &App) -> Option<FrozenLog> {
        let catalog = self.sources.as_ref()?.as_ref().ok()?;
        let output = if self.show_live {
            self.live.as_ref()?.freeze()
        } else {
            let batch = self.snapshots.as_ref()?.as_ref().ok()?;
            let mut output = FrozenOutput::new(if self.show_combined {
                "Current snapshot · combined, oldest first"
            } else {
                "Current snapshot · per source"
            });
            for snapshot in &batch.sources {
                if !snapshot.visible(!self.show_combined) {
                    continue;
                }
                let text = snapshot
                    .logs
                    .as_ref()
                    .filter(|_| !self.show_combined)
                    .map(|logs| logs.read(cx).value());
                output.source(
                    &snapshot.label,
                    snapshot.error.as_deref(),
                    text.as_deref(),
                    snapshot.logs.is_none(),
                );
            }
            if self.show_combined {
                let text = batch
                    .combined
                    .logs
                    .as_ref()
                    .map(|logs| logs.read(cx).value());
                output.combined(
                    batch.combined.timestamp_notice().as_deref(),
                    text.as_deref(),
                );
            }
            output
        };
        Some(FrozenLog {
            context: self.access.context_name().into(),
            deployment: catalog.deployment().clone(),
            sources: self.query.selected.clone(),
            source_notice: source_limit_notice(catalog),
            output,
        })
    }
}

pub(super) struct FrozenOutput {
    mode: &'static str,
    pub(super) text: String,
}

impl FrozenOutput {
    pub(super) fn new(mode: &'static str) -> Self {
        Self {
            mode,
            text: String::new(),
        }
    }

    pub(super) fn line(&mut self, text: &str) {
        self.text.push_str(text);
        self.text.push('\n');
    }

    fn source(&mut self, label: &str, error: Option<&str>, text: Option<&str>, empty: bool) {
        self.line(label);
        if let Some(error) = error {
            self.line(&format!("Error: {error}"));
        }
        if let Some(text) = text {
            self.line(text);
        }
        if empty && error.is_none() {
            self.line("No log lines.");
        }
        self.line("");
    }

    fn combined(&mut self, notice: Option<&str>, text: Option<&str>) {
        self.line("Combined logs · oldest first");
        if let Some(notice) = notice {
            self.line(notice);
        }
        self.line(text.unwrap_or("No log lines."));
    }
}

struct FrozenLog {
    context: String,
    deployment: DeploymentSelection,
    sources: Vec<DeploymentLogSource>,
    source_notice: Option<String>,
    output: FrozenOutput,
}

impl FrozenLog {
    fn save_new(&self, path: &Path) -> io::Result<()> {
        file_export::save_new(path, |file| {
            let mut writer = io::BufWriter::new(file);
            writeln!(writer, "Context: {:?}", self.context)?;
            writeln!(writer, "Namespace: {:?}", self.deployment.namespace)?;
            writeln!(
                writer,
                "Deployment: {:?} (UID {:?})",
                self.deployment.name, self.deployment.uid
            )?;
            for source in &self.sources {
                writeln!(
                    writer,
                    "Source: Pod {:?} (UID {:?}), container {:?}",
                    source.pod, source.pod_uid, source.container
                )?;
            }
            if let Some(notice) = &self.source_notice {
                writeln!(writer, "{notice}")?;
            }
            writeln!(writer, "Logs: {}\n", self.output.mode)?;
            writer.write_all(self.output.text.as_bytes())?;
            writer.flush()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::{DeploymentLogSource, DeploymentSelection, FrozenLog, FrozenOutput, LogExport};

    #[test]
    fn writes_frozen_combined_output_with_identities_and_preserves_existing_files() {
        let mut sources = vec![
            DeploymentLogSource {
                pod: "web-a".into(),
                pod_uid: "pod-a".into(),
                container: "app".into(),
            },
            DeploymentLogSource {
                pod: "web-b".into(),
                pod_uid: "pod-b".into(),
                container: "setup".into(),
            },
        ];
        let mut displayed = String::from(concat!(
            "[web-b / setup] 2026-11-30T00:00:00Z first\n",
            "[web-a / app] 2026-11-30T00:00:01Z second [line truncated]\n",
            "[web-b / setup] [timestamp unavailable] no clock",
        ));
        let mut output = FrozenOutput::new("Current snapshot · combined, oldest first");
        output.source(
            "web-a / app",
            Some("Could not finish that source."),
            None,
            false,
        );
        output.combined(
            Some("Lines with missing or invalid timestamps appear last (1)."),
            Some(&displayed),
        );
        let frozen = FrozenLog {
            context: "fixture".into(),
            deployment: DeploymentSelection {
                name: "web".into(),
                namespace: "team".into(),
                uid: "web-uid".into(),
            },
            sources: sources.clone(),
            source_notice: Some("Showing the first 128 sources.".into()),
            output,
        };
        displayed.push_str("\nnew output");
        sources[0].pod_uid = "replacement".into();

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("deployment-logs.txt");
        let expected = concat!(
            "Context: \"fixture\"\n",
            "Namespace: \"team\"\n",
            "Deployment: \"web\" (UID \"web-uid\")\n",
            "Source: Pod \"web-a\" (UID \"pod-a\"), container \"app\"\n",
            "Source: Pod \"web-b\" (UID \"pod-b\"), container \"setup\"\n",
            "Showing the first 128 sources.\n",
            "Logs: Current snapshot · combined, oldest first\n\n",
            "web-a / app\n",
            "Error: Could not finish that source.\n\n",
            "Combined logs · oldest first\n",
            "Lines with missing or invalid timestamps appear last (1).\n",
            "[web-b / setup] 2026-11-30T00:00:00Z first\n",
            "[web-a / app] 2026-11-30T00:00:01Z second [line truncated]\n",
            "[web-b / setup] [timestamp unavailable] no clock\n",
        );
        frozen.save_new(&dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), expected);
        let mut output = FrozenOutput::new("Current snapshot · per source");
        output.source(
            "web-a / app",
            None,
            Some("later first\nearlier second"),
            false,
        );
        output.source("web-b / setup", None, None, true);
        assert_eq!(
            output.text,
            "web-a / app\nlater first\nearlier second\n\nweb-b / setup\nNo log lines.\n\n"
        );
        let other = FrozenLog { output, ..frozen };
        assert_eq!(
            other.save_new(&dest).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), expected);
    }

    #[test]
    fn invalidated_export_completions_cannot_replace_a_new_notice() {
        let mut export = LogExport::default();
        export.clear();
        let old = export.revision;
        export.clear();
        assert!(!export.finish(old, Some(Ok(()))));
        assert!(export.notice.is_none());

        let current = export.revision;
        assert!(export.finish(current, Some(Err("Current request failed."))));
        assert!(!export.finish(old, Some(Ok(()))));
        assert_eq!(export.notice, Some(Err("Current request failed.")));
        export.clear();
        assert!(export.finish(export.revision, None));
        assert!(export.notice.is_none());
    }
}
