// SPDX-License-Identifier: Apache-2.0

//! Local semantic automation messages. Neither adapter accepts raw scripts.

use serde::{Deserialize, Serialize};

/// A native accessibility operation scoped to one Waymux session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AccessOperation {
    /// Start a private accessibility bus for apps spawned after this call.
    Enable,
    /// Inspect the accessibility subtree of exactly this window.
    Snapshot { window_id: u32 },
    /// Execute ordered steps, stopping at the first failure.
    Run {
        window_id: u32,
        steps: Vec<AccessStep>,
    },
}

/// Exact role and/or name to match in a window. Ambiguous matches are refused.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElementSelector {
    pub role: Option<String>,
    pub name: Option<String>,
}

/// One native action or read-back assertion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AccessStep {
    Invoke {
        target: ElementSelector,
        action: Option<String>,
    },
    SetText {
        target: ElementSelector,
        text: String,
    },
    Expect {
        target: ElementSelector,
        text: Option<String>,
        #[serde(default = "default_expect_timeout")]
        timeout_ms: u32,
    },
    WaitAbsent {
        target: ElementSelector,
        #[serde(default = "default_expect_timeout")]
        timeout_ms: u32,
    },
}

fn default_expect_timeout() -> u32 {
    2_000
}

/// Preorder accessibility row. `depth` preserves the tree structure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessNode {
    pub role: String,
    pub name: String,
    pub text: Option<String>,
    pub enabled: bool,
    pub actions: Vec<String>,
    pub depth: u16,
}

/// Native accessibility snapshot. A truncated tree cannot disambiguate an action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessResult {
    pub nodes: Vec<AccessNode>,
    pub truncated: bool,
}

/// One operation on a Chromium process that Waymux owns, never a host profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserOperation {
    Start {
        executable: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    Tabs,
    NewTab {
        url: String,
    },
    Frames {
        tab: String,
    },
    Navigate {
        tab: String,
        url: String,
    },
    Snapshot {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame: Option<String>,
    },
    Screenshot {
        tab: String,
    },
    Click {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
    },
    Type {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
        text: String,
    },
    Upload {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
        paths: Vec<String>,
    },
    Dialog {
        tab: String,
    },
    AcceptDialog {
        tab: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    DismissDialog {
        tab: String,
        id: String,
    },
    Downloads,
    CloseTab {
        tab: String,
    },
    Stop,
}
