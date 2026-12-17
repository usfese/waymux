// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
// Cold starts also wait for Chromium and the Wayland software renderer to initialize.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_REQUEST_BYTES: usize = 1 << 20;
const MAX_MESSAGE_BYTES: usize = 16 << 20;
const MAX_DOWNLOADS: usize = 128;

/// The only methods that may be sent to Chromium. User text is a parameter,
/// never a method name, browser flag, or JavaScript expression.
#[derive(Serialize)]
#[serde(tag = "method", content = "params", rename_all_fields = "camelCase")]
pub(super) enum Request<'a> {
    #[serde(rename = "Browser.getVersion")]
    GetVersion,
    #[serde(rename = "Browser.close")]
    CloseBrowser,
    #[serde(rename = "Browser.setDownloadBehavior")]
    SetDownloadBehavior {
        behavior: &'a str,
        download_path: &'a str,
        events_enabled: bool,
    },
    #[serde(rename = "Target.getTargets")]
    GetTargets,
    #[serde(rename = "Target.getTargetInfo")]
    GetTargetInfo { target_id: &'a str },
    #[serde(rename = "Target.createTarget")]
    CreateTarget { url: &'a str },
    #[serde(rename = "Target.attachToTarget")]
    AttachToTarget { target_id: &'a str, flatten: bool },
    #[serde(rename = "Target.closeTarget")]
    CloseTarget { target_id: &'a str },
    #[serde(rename = "Page.enable")]
    EnablePage,
    #[serde(rename = "Page.getFrameTree")]
    GetFrameTree,
    #[serde(rename = "Page.handleJavaScriptDialog")]
    HandleDialog {
        accept: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_text: Option<&'a str>,
    },
    #[serde(rename = "Page.setLifecycleEventsEnabled")]
    SetLifecycleEventsEnabled { enabled: bool },
    #[serde(rename = "Page.navigate")]
    Navigate { url: &'a str },
    #[serde(rename = "Page.bringToFront")]
    BringToFront,
    #[serde(rename = "Page.getLayoutMetrics")]
    GetLayoutMetrics,
    #[serde(rename = "Page.captureScreenshot")]
    CaptureScreenshot {
        format: &'a str,
        from_surface: bool,
        capture_beyond_viewport: bool,
    },
    #[serde(rename = "Accessibility.getFullAXTree")]
    GetAccessibilityTree { frame_id: &'a str },
    #[serde(rename = "Accessibility.getPartialAXTree")]
    GetAccessibilityNode { node_id: u32, fetch_relatives: bool },
    #[serde(rename = "Accessibility.getPartialAXTree")]
    GetAccessibilityBackendNode {
        backend_node_id: u32,
        fetch_relatives: bool,
    },
    #[serde(rename = "DOM.getDocument")]
    GetDocument { depth: u32 },
    #[serde(rename = "DOM.getFrameOwner")]
    GetFrameOwner { frame_id: &'a str },
    #[serde(rename = "DOM.pushNodesByBackendIdsToFrontend")]
    PushBackendNodes { backend_node_ids: &'a [u32] },
    #[serde(rename = "DOM.describeNode")]
    DescribeBackendNode { backend_node_id: u32, depth: u32 },
    #[serde(rename = "DOM.getBoxModel")]
    GetBoxModel { backend_node_id: u32 },
    #[serde(rename = "DOM.querySelectorAll")]
    QuerySelectorAll { node_id: u32, selector: &'a str },
    #[serde(rename = "DOM.scrollIntoViewIfNeeded")]
    ScrollIntoView { node_id: u32 },
    #[serde(rename = "DOM.getContentQuads")]
    GetContentQuads { node_id: u32 },
    #[serde(rename = "DOM.getNodeForLocation")]
    GetNodeForLocation { x: i32, y: i32 },
    #[serde(rename = "DOM.focus")]
    Focus { node_id: u32 },
    #[serde(rename = "DOM.describeNode")]
    DescribeNode { node_id: u32 },
    #[serde(rename = "DOM.setFileInputFiles")]
    SetFileInputFiles { node_id: u32, files: &'a [String] },
    #[serde(rename = "Input.dispatchMouseEvent")]
    DispatchMouseEvent {
        #[serde(rename = "type")]
        kind: MouseEvent,
        x: i32,
        y: i32,
        button: &'a str,
        click_count: u8,
    },
    #[serde(rename = "Input.insertText")]
    InsertText { text: &'a str },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum MouseEvent {
    MousePressed,
    MouseReleased,
}

#[derive(Deserialize)]
pub(super) struct Ack {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(flatten)]
    request: Request<'a>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    id: Option<u64>,
    result: Option<Value>,
    error: Option<CdpError>,
    method: Option<String>,
    session_id: Option<String>,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct CdpError {
    code: i32,
    message: String,
}

pub(super) struct Cdp {
    pipe: BufReader<UnixStream>,
    in_frame: Vec<u8>,
    next_id: u64,
    connected: bool,
    ready_loaders: VecDeque<(String, String)>,
    dialogs: HashMap<String, Dialog>,
    interrupted: HashSet<u64>,
    next_dialog: u64,
    downloads: VecDeque<Download>,
    downloads_truncated: bool,
}

impl Cdp {
    pub(super) fn new(pipe: UnixStream) -> Self {
        Self {
            pipe: BufReader::new(pipe),
            in_frame: Vec::new(),
            next_id: 1,
            connected: true,
            ready_loaders: VecDeque::new(),
            dialogs: HashMap::new(),
            interrupted: HashSet::new(),
            next_dialog: 1,
            downloads: VecDeque::new(),
            downloads_truncated: false,
        }
    }

    pub(super) fn is_connected(&self) -> bool {
        self.connected
    }

    pub(super) fn dialog(&self, session: &str) -> Option<&Dialog> {
        self.dialogs.get(session)
    }

    pub(super) fn forget_session(&mut self, session: &str) {
        self.dialogs.remove(session);
    }

    pub(super) async fn release(&mut self, session: &str, request: Request<'_>) -> Result<()> {
        if let Some(message) = self
            .exchange(Some(session), request, COMMAND_TIMEOUT, true)
            .await?
        {
            let _: Ack = decode(message)?;
        }
        Ok(())
    }

    pub(super) async fn ack(
        &mut self,
        session_id: Option<&str>,
        request: Request<'_>,
    ) -> Result<()> {
        let _: Ack = self.request(session_id, request).await?;
        Ok(())
    }

    pub(super) async fn handshake<T: DeserializeOwned>(&mut self) -> Result<T> {
        self.request_with_timeout(None, Request::GetVersion, HANDSHAKE_TIMEOUT)
            .await
    }

    pub(super) async fn request<T: DeserializeOwned>(
        &mut self,
        session_id: Option<&str>,
        request: Request<'_>,
    ) -> Result<T> {
        self.request_with_timeout(session_id, request, COMMAND_TIMEOUT)
            .await
    }

    async fn request_with_timeout<T: DeserializeOwned>(
        &mut self,
        session_id: Option<&str>,
        request: Request<'_>,
        deadline: Duration,
    ) -> Result<T> {
        let reply = self.exchange(session_id, request, deadline, false).await?;
        decode(reply.context("Chromium response has no reply")?)
    }

    async fn exchange(
        &mut self,
        session_id: Option<&str>,
        request: Request<'_>,
        deadline: Duration,
        interrupt_on_dialog: bool,
    ) -> Result<Option<Message>> {
        let id = self.next_id;
        self.next_id += 1;
        let mut out = serde_json::to_vec(&Envelope {
            id,
            session_id,
            request,
        })?;
        ensure!(
            out.len() < MAX_REQUEST_BYTES,
            "Chromium request exceeds {MAX_REQUEST_BYTES} bytes"
        );
        out.push(0);

        self.connected = false;
        let message = timeout(deadline, async {
            self.pipe
                .get_mut()
                .write_all(&out)
                .await
                .context("write Chromium debugging pipe")?;
            loop {
                let message = self.receive().await?;
                match message.id {
                    Some(reply_id) if reply_id == id => return Ok(Some(message)),
                    Some(reply_id) if self.interrupted.remove(&reply_id) => {}
                    Some(_) => bail!("unexpected reply id from Chromium"),
                    None => {
                        self.record_event(message);
                        if interrupt_on_dialog
                            && session_id.is_some_and(|session| self.dialog(session).is_some())
                        {
                            // The input reply may wait for a synchronous dialog to close.
                            self.interrupted.insert(id);
                            return Ok(None);
                        }
                    }
                }
            }
        })
        .await
        .context("Chromium command timed out")??;
        self.connected = true;
        Ok(message)
    }

    pub(super) async fn wait_for_document(&mut self, session: &str, loader: &str) -> Result<()> {
        let result = timeout(NAVIGATION_TIMEOUT, async {
            loop {
                if self
                    .ready_loaders
                    .iter()
                    .any(|(ready_session, ready_loader)| {
                        ready_session == session && ready_loader == loader
                    })
                {
                    return Ok(());
                }
                let message = self.receive().await?;
                if message.id.is_some_and(|id| self.interrupted.remove(&id)) {
                    continue;
                }
                ensure!(
                    message.id.is_none(),
                    "unexpected reply while waiting for Chromium navigation"
                );
                self.record_event(message);
            }
        })
        .await;
        self.ready_loaders.clear();
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.connected = false;
                Err(error)
            }
            // receive() retains partial messages, so a document timeout does
            // not break the stream or require stopping Chromium.
            Err(_) => bail!("Chromium did not finish loading the document"),
        }
    }

    async fn receive(&mut self) -> Result<Message> {
        // CDP's pipe transport uses NUL-terminated JSON. Bound each message
        // before appending bytes, including messages without a terminator.
        loop {
            let buf = self
                .pipe
                .fill_buf()
                .await
                .context("read Chromium debugging pipe")?;
            ensure!(!buf.is_empty(), "Chromium closed its debugging pipe");
            let end = buf.iter().position(|byte| *byte == 0);
            let count = end.unwrap_or(buf.len());
            ensure!(
                self.in_frame.len() + count <= MAX_MESSAGE_BYTES,
                "Chromium response exceeds {MAX_MESSAGE_BYTES} bytes"
            );
            self.in_frame.extend_from_slice(&buf[..count]);
            self.pipe.consume(count + usize::from(end.is_some()));
            if end.is_some() {
                let message = serde_json::from_slice(&self.in_frame)
                    .context("decode Chromium debugging message");
                self.in_frame.clear();
                self.in_frame.shrink_to(256 << 10);
                return message;
            }
        }
    }

    fn record_event(&mut self, message: Message) {
        match message.method.as_deref() {
            Some("Page.lifecycleEvent") => {
                let (Some(session), Ok(event)) = (
                    message.session_id,
                    serde_json::from_value::<Lifecycle>(message.params),
                ) else {
                    return;
                };
                if event.name != "DOMContentLoaded" {
                    return;
                }
                if self.ready_loaders.len() == 16 {
                    self.ready_loaders.pop_front();
                }
                self.ready_loaders.push_back((session, event.loader_id));
            }
            Some("Page.javascriptDialogOpening") => {
                if let (Some(session), Ok(opening)) = (
                    message.session_id,
                    serde_json::from_value::<DialogOpening>(message.params),
                ) {
                    let id = self.next_dialog.to_string();
                    self.next_dialog += 1;
                    self.dialogs.insert(session, Dialog { id, opening });
                }
            }
            Some("Page.javascriptDialogClosed") => {
                if let Some(session) = message.session_id {
                    self.dialogs.remove(&session);
                }
            }
            Some("Browser.downloadWillBegin") => {
                let Ok(event) = serde_json::from_value::<DownloadStart>(message.params) else {
                    return;
                };
                if !valid_guid(&event.guid) {
                    return;
                }
                if self.downloads.len() == MAX_DOWNLOADS {
                    self.downloads.pop_front();
                    self.downloads_truncated = true;
                }
                self.downloads.push_back(Download {
                    id: event.guid,
                    name: event.suggested_filename,
                    state: DownloadState::InProgress,
                });
            }
            Some("Browser.downloadProgress") => {
                let Ok(event) = serde_json::from_value::<DownloadProgress>(message.params) else {
                    return;
                };
                if let Some(download) = self
                    .downloads
                    .iter_mut()
                    .rev()
                    .find(|download| download.id == event.guid)
                {
                    download.state = event.state;
                }
            }
            _ => {}
        }
    }

    pub(super) async fn downloads(&self, directory: &Path) -> Value {
        let mut entries = Vec::with_capacity(self.downloads.len());
        for download in &self.downloads {
            let mut path = None;
            if matches!(download.state, DownloadState::Completed) {
                let file = directory.join(&download.id);
                if tokio::fs::symlink_metadata(&file)
                    .await
                    .is_ok_and(|md| md.is_file())
                {
                    path = Some(file);
                }
            }
            entries.push(json!({
                "id": download.id,
                "name": download.name,
                "state": download.state,
                "path": path,
            }));
        }
        json!({"directory": directory, "downloads": entries, "truncated": self.downloads_truncated})
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lifecycle {
    loader_id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadStart {
    guid: String,
    suggested_filename: String,
}

#[derive(Deserialize)]
struct DownloadProgress {
    guid: String,
    state: DownloadState,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all(serialize = "snake_case", deserialize = "camelCase"))]
enum DownloadState {
    InProgress,
    Completed,
    Canceled,
}

struct Download {
    id: String,
    name: String,
    state: DownloadState,
}

fn valid_guid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn decode<T: DeserializeOwned>(message: Message) -> Result<T> {
    if let Some(error) = message.error {
        bail!("Chromium: {} (CDP {})", error.message, error.code);
    }
    let result = message.result.context("Chromium response has no result")?;
    serde_json::from_value(result).context("decode Chromium command result")
}

#[derive(Serialize)]
pub(super) struct Dialog {
    pub(super) id: String,
    #[serde(flatten)]
    pub(super) opening: DialogOpening,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(super) struct DialogOpening {
    #[serde(rename(deserialize = "type"))]
    pub(super) kind: String,
    message: String,
    url: String,
    frame_id: String,
    default_prompt: String,
}
