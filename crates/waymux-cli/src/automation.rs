// SPDX-License-Identifier: Apache-2.0

//! Local-only automation requests and optional before/after evidence.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use waymux_cli::Connection;
use waymux_protocol::{
    AccessOperation, AccessStep, BrowserOperation, RequestMethod, ScreenshotFormat,
    SessionCtlScreenshot,
};

use super::CliError;

pub(super) enum Command {
    Accessibility(AccessOperation),
    Browser(BrowserOperation),
}

impl Command {
    pub(super) fn parse(command: &str, op: &str) -> Result<Self> {
        fn parse_op<T: DeserializeOwned>(op: &str) -> Result<T> {
            serde_json::from_str(op)
                .map_err(|err| CliError::bad_request(format!("invalid --op JSON: {err}")))
        }
        if command == "accessibility" {
            Ok(Self::Accessibility(parse_op(op)?))
        } else {
            Ok(Self::Browser(parse_op(op)?))
        }
    }

    fn request(self, name: String) -> RequestMethod {
        match self {
            Self::Accessibility(op) => RequestMethod::Accessibility { name, op },
            Self::Browser(op) => RequestMethod::Browser { name, op },
        }
    }

    fn trace_scope(&self) -> Option<(&'static str, Scope, Value)> {
        match self {
            Self::Accessibility(AccessOperation::Run { window_id, steps }) => {
                let steps: Vec<_> = steps
                    .iter()
                    .map(|step| {
                        let (kind, target) = match step {
                            AccessStep::Invoke { target, .. } => ("invoke", target),
                            AccessStep::SetText { target, .. } => ("set_text", target),
                            AccessStep::Expect { target, .. } => ("expect", target),
                            AccessStep::WaitAbsent { target, .. } => ("wait_absent", target),
                        };
                        json!({"kind": kind, "target": target})
                    })
                    .collect();
                Some((
                    "accessibility run",
                    Scope::Window(*window_id),
                    json!({"window_id": window_id, "steps": steps}),
                ))
            }
            Self::Browser(op) => {
                let (kind, tab, selector, reference) = match op {
                    BrowserOperation::Navigate { tab, .. } => ("browser navigate", tab, None, None),
                    BrowserOperation::Click {
                        tab,
                        selector,
                        reference,
                    } => (
                        "browser click",
                        tab,
                        selector.as_deref(),
                        reference.as_deref(),
                    ),
                    BrowserOperation::Type {
                        tab,
                        selector,
                        reference,
                        ..
                    } => (
                        "browser type",
                        tab,
                        selector.as_deref(),
                        reference.as_deref(),
                    ),
                    BrowserOperation::Upload {
                        tab,
                        selector,
                        reference,
                        ..
                    } => (
                        "browser upload",
                        tab,
                        selector.as_deref(),
                        reference.as_deref(),
                    ),
                    BrowserOperation::AcceptDialog { tab, id, .. } => {
                        ("browser accept_dialog", tab, None, Some(id.as_str()))
                    }
                    BrowserOperation::DismissDialog { tab, id } => {
                        ("browser dismiss_dialog", tab, None, Some(id.as_str()))
                    }
                    _ => return None,
                };
                Some((
                    kind,
                    Scope::Tab(tab.clone()),
                    json!({"tab": tab, "selector": selector, "ref": reference}),
                ))
            }
            _ => None,
        }
    }
}

enum Scope {
    Window(u32),
    Tab(String),
}

impl Scope {
    fn snapshot_request(&self, name: String) -> RequestMethod {
        match self {
            Self::Window(window_id) => RequestMethod::Accessibility {
                name,
                op: AccessOperation::Snapshot {
                    window_id: *window_id,
                },
            },
            Self::Tab(tab) => RequestMethod::Browser {
                name,
                op: BrowserOperation::Snapshot {
                    tab: tab.clone(),
                    frame: None,
                },
            },
        }
    }

    async fn screenshot(&self, conn: &mut Connection, name: String) -> Result<Vec<u8>> {
        match self {
            Self::Window(window_id) => Ok(conn
                .request(RequestMethod::Screenshot {
                    name,
                    window_id: Some(*window_id),
                    format: ScreenshotFormat::Png,
                })
                .await?
                .decode_result::<SessionCtlScreenshot>()?
                .png),
            Self::Tab(tab) => {
                let data = request(
                    conn,
                    RequestMethod::Browser {
                        name,
                        op: BrowserOperation::Screenshot { tab: tab.clone() },
                    },
                )
                .await?;
                let png = data["png_b64"].as_str().context("missing browser PNG")?;
                Ok(base64::engine::general_purpose::STANDARD.decode(png)?)
            }
        }
    }

    async fn capture(
        &self,
        conn: &mut Connection,
        name: &str,
        trace: &Path,
        phase: &str,
    ) -> Result<Value> {
        let state = match request(conn, self.snapshot_request(name.to_owned())).await {
            Ok(value) => {
                let file = format!("{phase}.json");
                write_json(&trace.join(&file), &value)?;
                json!({"file": file})
            }
            Err(err) => json!({"error": err.to_string()}),
        };
        let screenshot = match self.screenshot(conn, name.to_owned()).await {
            Ok(bytes) => {
                let file = format!("{phase}.png");
                create_file(&trace.join(&file))?.write_all(&bytes)?;
                json!({"file": file})
            }
            Err(err) => json!({"error": err.to_string()}),
        };
        Ok(json!({"state": state, "screenshot": screenshot}))
    }
}

async fn request(conn: &mut Connection, method: RequestMethod) -> Result<Value> {
    Ok(conn.request(method).await?.decode_result()?)
}

pub(super) async fn run(
    conn: &mut Connection,
    name: String,
    command: Command,
    trace: Option<&Path>,
) -> Result<Value> {
    let Some(trace) = trace else {
        return request(conn, command.request(name)).await;
    };
    let (kind, scope, target) = command.trace_scope().ok_or_else(|| {
        CliError::bad_request(
            "--trace-dir requires accessibility run or browser navigate/click/type/upload",
        )
    })?;
    if !trace.is_absolute() {
        return Err(CliError::bad_request(
            "--trace-dir must be an absolute new directory",
        ));
    }
    DirBuilder::new()
        .mode(0o700)
        .create(trace)
        .with_context(|| format!("create trace directory {}", trace.display()))?;
    let mut manifest = create_file(&trace.join("trace.json"))?;
    let before = scope.capture(conn, &name, trace, "before").await?;
    let action = request(conn, command.request(name.clone())).await;
    let after = scope.capture(conn, &name, trace, "after").await;
    let (after, write_error) = match after {
        Ok(value) => (value, None),
        Err(err) => (json!({"error": err.to_string()}), Some(err)),
    };
    let manifest_result = serde_json::to_writer_pretty(
        &mut manifest,
        &json!({
            "operation": kind,
            "session": name,
            "target": target,
            "ok": action.is_ok(),
            "error": action.as_ref().err().map(ToString::to_string),
            "before": before,
            "after": after,
        }),
    );
    let mut data = action?;
    manifest_result.context("action succeeded, but writing trace.json failed")?;
    if let Some(err) = write_error {
        return Err(err.context("action succeeded, but writing after-action evidence failed"));
    }
    data.as_object_mut()
        .ok_or_else(|| anyhow!("expected an object response for {kind}"))?
        .insert("trace_dir".into(), json!(trace));
    Ok(data)
}

fn create_file(path: &Path) -> io::Result<std::fs::File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    serde_json::to_writer_pretty(create_file(path)?, value)?;
    Ok(())
}
