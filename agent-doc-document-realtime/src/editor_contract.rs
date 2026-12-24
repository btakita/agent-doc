//! Shared binary/plugin vocabulary for Lazily document authority.
//!
//! These names are transport capabilities, not alternate state stores. The
//! Rust core and editor plugins use the same tokens at the Lazily seam so the
//! implementation cannot silently drift into a second live-buffer model.

/// The editor supplies a complete visible-value observation through Lazily
/// current state; operator mutation provenance is carried separately.
pub const OPERATOR_TEXT_AUTHORITY_CAPABILITY: &str = "operator_text_authority_v1";

/// The editor reports Lazily delivery receipts for visible-write proof.
pub const LAZILY_TRANSPORT_RECEIPTS_CAPABILITY: &str = "lazily_transport_receipts_v1";

/// The editor originates ordinary local mutations as bounded causal splices.
///
/// Full document values remain bootstrap/recovery observations and may not be
/// promoted to operator mutations by diffing them against an adapter shadow.
pub const BOUNDED_EDITOR_SPLICES_CAPABILITY: &str = "bounded_editor_splices_v1";

/// The editor consumes the shared typed intent vocabulary over its PID-scoped
/// endpoint. Adapters advertise this only after every intent they accept has the
/// same fail-closed and receipt behavior as the Rust contract.
pub const TYPED_EDITOR_INTENTS_CAPABILITY: &str = "typed_editor_intents_v1";

/// The editor and core can exchange the lossless semantic cell tree.
pub const LOSSLESS_TREE_CRDT_CAPABILITY: &str = "lossless_tree_crdt_v1";

/// `#ctrlkillreregister` Tier 3 — the editor asks `agent_doc_peer_replicas_missing`
/// about itself on startup and on reconnect, and rebuilds whatever it names.
///
/// This is a **retirement condition**, not a feature flag. A peer advertising it
/// repairs itself from replicated state, so the controller's Tier 1 restart fan-out
/// must skip it: that push exists only for plugins predating the pull, and every
/// push is a delivery that can fail to reach its endpoint (`reload-lib reached 1/4
/// endpoints`). Retiring per-peer off the converged registration set means neither
/// side needs to be upgraded first and there is no flag day.
pub const PEER_REPLICA_PULL_CAPABILITY: &str = "peer_replica_pull_v1";

/// The adapter exposes its production CRDT forwarder, controller transport, and
/// native FFI node through the headless cross-editor conformance harness.
pub const CROSS_EDITOR_NATIVE_HARNESS_CAPABILITY: &str = "cross_editor_native_harness_v1";

/// The adapter recovers on its own when the controller socket has no listener.
///
/// `#rebootselfheal`. A host reboot leaves the socket in one of two states that
/// both mean "nothing is listening" — the file vanished with the tmpfs
/// (`ENOENT`), or it outlived the process that bound it (`ECONNREFUSED`) — and
/// neither is fixable by retrying the connect. An adapter that surfaces either
/// verbatim stays broken until a human deletes the socket by hand, which is what
/// happened on 2026-08-03 after an X11 wedge and reboot.
///
/// Recovery must **delegate**: the binary already adopts a live controller,
/// unlinks a stale socket file, and launches. An adapter that reimplements any
/// of that is how the editor and the binary drift into disagreeing about
/// controller liveness. It applies only to operator-initiated lanes — the
/// passive editor-surface observation lane must still never launch a controller.
pub const CONTROLLER_REBOOT_SELF_HEAL_CAPABILITY: &str = "controller_reboot_self_heal_v1";

/// The adapter can surface the project-owned tmux session in an IDE terminal.
/// Conditional peers may require an optional host terminal plugin at runtime.
pub const IDE_HOSTED_TMUX_CAPABILITY: &str = "ide_hosted_tmux_v1";

/// Required capabilities for a plugin that participates in live authority.
pub const REQUIRED_LAZILY_EDITOR_CAPABILITIES: [&str; 2] = [
    OPERATOR_TEXT_AUTHORITY_CAPABILITY,
    LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
];

pub fn has_capability(capabilities: &[String], required: &str) -> bool {
    capabilities.iter().any(|capability| capability == required)
}

/// Editor kind a Zed `agent-doc zed-lsp` replica registration names.
///
/// `expected_editor_plugin_version` keys plugin generations by kind; under this
/// key it returns `AGENT_DOC_EXPECTED_ZED_PLUGIN_VERSION`, the version in
/// `editors/zed/extension.toml`.
pub const ZED_EDITOR_KIND: &str = "zed";

/// Capabilities `zed-lsp` advertises in its registration.
///
/// It must equal the `supported`/`conditional` set of the `zed` column of
/// `editors/plugin-parity.tsv`. The `editor_contract` test pins the two
/// together, so a capability graduates in both places in one change, and
/// `tests/editor_conformance.rs` lets it graduate only while every scenario
/// that proves it passes at L1 for the Zed kind (`editors/EDITOR-API.md`
/// section 5). `bounded_editor_splices_v1` graduated in phase P2: Zed's LSP
/// client sends incremental changes, and `local_edit_bounded_splice` passes.
/// `controller_reboot_self_heal_v1` graduated once `controller_restart_self_heal`
/// and `divergent_history_reregister` passed at L1 for Zed.
pub const ZED_LSP_CAPABILITIES: &[&str] = &[
    BOUNDED_EDITOR_SPLICES_CAPABILITY,
    CONTROLLER_REBOOT_SELF_HEAL_CAPABILITY,
];

/// Capabilities `editor-lsp --editor nvim` advertises in its registration.
///
/// It must equal the `supported`/`conditional` set of the `nvim` column of
/// `editors/plugin-parity.tsv`, and `tests/editor_conformance.rs` lets a cell
/// graduate only while every scenario that proves it passes at L1 for the
/// Neovim kind and at L2 in a real Neovim running `editors/nvim`
/// (`editors/EDITOR-API.md` section 5, phase P3). `bounded_editor_splices_v1`
/// graduated in P3: the client sends Neovim's exact byte changes
/// (`on_bytes`), and `local_edit_bounded_splice` passes at L1 and L2.
/// `controller_reboot_self_heal_v1` graduated with it:
/// `controller_restart_self_heal` and `divergent_history_reregister` pass at
/// L1 and in a real Neovim. `operator_text_authority_v1` and
/// `lazily_transport_receipts_v1` graduated in P8, when the bridge joined the
/// reliable-sync authority plane (section 3.8): every scenario that proves
/// them, `liveness_membership_published` and `persist_receipt_recorded`
/// among them, passes at L1 and in a real Neovim.
/// `peer_replica_pull_v1` graduated when `peer_replica_pull_rebuilds` passed
/// at L1 for this kind and at L2 in a real Neovim: the bridge asks
/// `peer_replicas_missing` on its pull interval, and only this column
/// advertises the capability.
pub const NVIM_LSP_CAPABILITIES: &[&str] = &[
    OPERATOR_TEXT_AUTHORITY_CAPABILITY,
    LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
    BOUNDED_EDITOR_SPLICES_CAPABILITY,
    PEER_REPLICA_PULL_CAPABILITY,
    CONTROLLER_REBOOT_SELF_HEAL_CAPABILITY,
];

/// Capabilities `editor-lsp --editor emacs` advertises in its registration.
///
/// It must equal the `supported`/`conditional` set of the `emacs` column of
/// `editors/plugin-parity.tsv`, and `tests/editor_conformance.rs` lets a cell
/// graduate only while every scenario that proves it passes at L1 for the
/// Emacs kind and at L2 in a real Emacs running `editors/emacs` under eglot
/// (`editors/EDITOR-API.md` section 5, phase P5). `bounded_editor_splices_v1`
/// graduated in P5: eglot reports each change from `before-change-functions`
/// and `after-change-functions`, so `local_edit_bounded_splice` passes at L1
/// and L2. `controller_reboot_self_heal_v1` graduated with it:
/// `controller_restart_self_heal` and `divergent_history_reregister` pass at
/// L1 and in a real Emacs. `operator_text_authority_v1` and
/// `lazily_transport_receipts_v1` graduated in P8 with Neovim's and Vim's,
/// once the client stopped deferring a save on request over a file that
/// already holds exactly the revision, and the L2 harness answered Emacs's
/// own "changed on disk" question as the operator would, so
/// `third_party_disk_change_not_adopted`, `liveness_membership_published`
/// and `persist_receipt_recorded` pass at L1 and in a real Emacs.
pub const EMACS_LSP_CAPABILITIES: &[&str] = &[
    OPERATOR_TEXT_AUTHORITY_CAPABILITY,
    LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
    BOUNDED_EDITOR_SPLICES_CAPABILITY,
    CONTROLLER_REBOOT_SELF_HEAL_CAPABILITY,
];

/// Capabilities `editor-lsp --editor vim` advertises in its registration.
///
/// It must equal the `supported`/`conditional` set of the `vim` column of
/// `editors/plugin-parity.tsv`, and `tests/editor_conformance.rs` lets a cell
/// graduate only while every scenario that proves it passes at L1 for the
/// Vim kind and at L2 in a real Vim running `editors/vim`
/// (`editors/EDITOR-API.md` section 5, phase P6). `bounded_editor_splices_v1`
/// graduated in P6: the client starts each change at the earliest column
/// `listener_add` reports and ends it at the common tail, so
/// `local_edit_bounded_splice` passes at L1 and L2.
/// `controller_reboot_self_heal_v1` graduated with it:
/// `controller_restart_self_heal` and `divergent_history_reregister` pass at
/// L1 and in a real Vim. `operator_text_authority_v1` and
/// `lazily_transport_receipts_v1` graduated in P8 with Neovim's, once the
/// client reported a reload as a reopen and stopped saving on request over
/// another program's write, so `third_party_disk_change_not_adopted`,
/// `liveness_membership_published` and `persist_receipt_recorded` pass at L1
/// and in a real Vim.
pub const VIM_LSP_CAPABILITIES: &[&str] = &[
    OPERATOR_TEXT_AUTHORITY_CAPABILITY,
    LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
    BOUNDED_EDITOR_SPLICES_CAPABILITY,
    CONTROLLER_REBOOT_SELF_HEAL_CAPABILITY,
];

/// Layout authority of an editor whose host exposes no pane, split, or
/// focused-editor surface to an extension. Such an editor is routed by
/// document only: the controller never derives tmux columns from it.
pub const DOCUMENT_ONLY_LAYOUT_AUTHORITY: &str = "document_only";

/// An editor served by the binary-hosted LSP bridge (`agent-doc editor-lsp
/// --editor <kind>`, `editors/EDITOR-API.md` section 3).
///
/// The bridge owns the CRDT replica, controller registration, the pull loop,
/// and binary handoff; the editor is only an LSP client. A new client is one
/// new variant here, so every place that keys on the kind is an exhaustive
/// `match` the compiler points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BridgeEditorKind {
    Zed,
    Nvim,
    Vim,
    Emacs,
}

/// How the controller treats the editor package generation a bridge
/// registration names (`editor_version`, `editors/EDITOR-API.md` section 3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeClientVersionPolicy {
    /// The release pairs a package version with this kind
    /// (`expected_editor_plugin_version`), and a mismatch is `stale`.
    ReleasePaired,
    /// The version is reported, never compared. The client keeps no CRDT
    /// state and ships no release-paired package, so the only generation
    /// that can skew is the bridge binary (`editor_binary_version`).
    Informational,
}

impl BridgeEditorKind {
    pub const ALL: [Self; 4] = [Self::Zed, Self::Nvim, Self::Vim, Self::Emacs];

    /// The `editor_kind` a registration names, and the `--editor` value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zed => ZED_EDITOR_KIND,
            Self::Nvim => "nvim",
            Self::Vim => "vim",
            Self::Emacs => "emacs",
        }
    }

    /// Parse an `--editor` value or a registered `editor_kind`.
    pub fn parse(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "zed" => Some(Self::Zed),
            "nvim" | "neovim" => Some(Self::Nvim),
            "vim" => Some(Self::Vim),
            "emacs" => Some(Self::Emacs),
            _ => None,
        }
    }

    /// The kind an LSP `clientInfo.name` names, when `--editor` is absent.
    ///
    /// Zed sends `Zed`, Neovim `Neovim`, eglot `Eglot`, lsp-mode `emacs`, and
    /// Vim LSP clients `Vim`; only the first word is significant.
    pub fn from_client_name(name: &str) -> Option<Self> {
        let first = name.split_whitespace().next()?.to_ascii_lowercase();
        match first.as_str() {
            "eglot" | "lsp-mode" => Some(Self::Emacs),
            other => Self::parse(other),
        }
    }

    /// The `source` field of every controller request this bridge sends.
    pub fn request_source(self) -> String {
        format!("{}_lsp", self.as_str())
    }

    /// The bridge kind a controller request `source` names: exactly
    /// `<kind>_lsp`, `<kind>-lsp`, or the bare kind.
    pub fn from_request_source(source: &str) -> Option<Self> {
        let source = source.trim();
        let kind = source
            .strip_suffix("_lsp")
            .or_else(|| source.strip_suffix("-lsp"))
            .unwrap_or(source);
        Self::parse(kind)
    }

    /// Prefix of the replica identity `<prefix>:<pid>:<uri hash>`.
    pub fn identity_prefix(self) -> String {
        format!("{}-lsp", self.as_str())
    }

    /// Capabilities this bridge client advertises at registration: the
    /// `supported`/`conditional` cells of its `plugin-parity.tsv` column.
    /// Every kind has a column; a new client starts with every row staged.
    pub const fn capabilities(self) -> &'static [&'static str] {
        match self {
            Self::Zed => ZED_LSP_CAPABILITIES,
            Self::Nvim => NVIM_LSP_CAPABILITIES,
            Self::Emacs => EMACS_LSP_CAPABILITIES,
            Self::Vim => VIM_LSP_CAPABILITIES,
        }
    }

    pub const fn version_policy(self) -> BridgeClientVersionPolicy {
        match self {
            Self::Zed => BridgeClientVersionPolicy::ReleasePaired,
            Self::Nvim | Self::Vim | Self::Emacs => BridgeClientVersionPolicy::Informational,
        }
    }
}

impl std::fmt::Display for BridgeEditorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BridgeEditorKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| {
            format!(
                "unknown bridge editor {value:?}; expected one of {}",
                Self::ALL.map(Self::as_str).join(", ")
            )
        })
    }
}

/// How an editor may route, as it declares in `replica_register` and on an
/// `editor_route` request (`layout_authority`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorLayoutAuthority {
    /// The host exposes no layout; route by document only.
    DocumentOnly,
    /// The JetBrains Client's measured geometry owns the layout (GH #376).
    FrontendMeasured,
    /// The editor's own layout evidence (the default when undeclared).
    Editor,
    /// A value this build does not know; kept for reporting.
    Other(String),
}

impl EditorLayoutAuthority {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            DOCUMENT_ONLY_LAYOUT_AUTHORITY => Self::DocumentOnly,
            "frontend_measured" => Self::FrontendMeasured,
            "editor" => Self::Editor,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::DocumentOnly => DOCUMENT_ONLY_LAYOUT_AUTHORITY,
            Self::FrontendMeasured => "frontend_measured",
            Self::Editor => "editor",
            Self::Other(other) => other,
        }
    }
}

/// Why a route is routed by document only, reported in
/// `controller_editor_route_document_only reason=…`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentOnlyRoutingReason {
    /// The request declared `layout_authority=document_only`.
    DeclaredDocumentOnly,
    /// The request declared nothing and its `source` is a bridge client,
    /// whose host exposes no layout to LSP.
    BridgeExposesNoLayout,
}

impl DocumentOnlyRoutingReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeclaredDocumentOnly => "declared_document_only",
            Self::BridgeExposesNoLayout => "bridge_exposes_no_layout",
        }
    }
}

/// The layout authority the controller applies to an editor request.
///
/// The declaration wins. An undeclared request from a bridge client
/// (`<kind>_lsp`) defaults to [`EditorLayoutAuthority::DocumentOnly`], which
/// keeps a Zed request from an older extension routed by document only;
/// every other undeclared request keeps the editor's own layout.
pub fn effective_layout_authority(
    source_or_kind: Option<&str>,
    declared: Option<&str>,
) -> EditorLayoutAuthority {
    match declared.map(str::trim).filter(|value| !value.is_empty()) {
        Some(declared) => EditorLayoutAuthority::parse(declared),
        None if source_or_kind
            .and_then(BridgeEditorKind::from_request_source)
            .is_some() =>
        {
            EditorLayoutAuthority::DocumentOnly
        }
        None => EditorLayoutAuthority::Editor,
    }
}

/// The reason an editor route must be routed by document only, or `None`
/// when the editor may supply layout evidence.
///
/// This is the single policy both the controller (which drops the layout
/// evidence of such a route) and the bridge (which declares
/// [`DOCUMENT_ONLY_LAYOUT_AUTHORITY`]) derive from. It follows the declared
/// `layout_authority`, never the editor's name.
pub fn editor_route_document_only_reason(
    source_or_kind: Option<&str>,
    declared: Option<&str>,
) -> Option<DocumentOnlyRoutingReason> {
    let declared = declared.map(str::trim).filter(|value| !value.is_empty());
    match effective_layout_authority(source_or_kind, declared) {
        EditorLayoutAuthority::DocumentOnly if declared.is_some() => {
            Some(DocumentOnlyRoutingReason::DeclaredDocumentOnly)
        }
        EditorLayoutAuthority::DocumentOnly => {
            Some(DocumentOnlyRoutingReason::BridgeExposesNoLayout)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLUGIN_PARITY: &str = include_str!("../../editors/plugin-parity.tsv");
    const JETBRAINS_SOURCES: &[&str] = &[
        include_str!(
            "../../editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/TypingTracker.kt"
        ),
        include_str!(
            "../../editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"
        ),
        include_str!(
            "../../editors/jetbrains/src/test/kotlin/com/github/btakita/agentdoc/CrossEditorHarnessMain.kt"
        ),
        include_str!(
            "../../editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CpRouteClient.kt"
        ),
        include_str!(
            "../../editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/EditorTabSyncListener.kt"
        ),
        include_str!(
            "../../editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"
        ),
        include_str!(
            "../../editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/IdeTerminalHost.kt"
        ),
    ];
    const VSCODE_SOURCES: &[&str] = &[
        include_str!("../../editors/vscode/src/native.ts"),
        include_str!("../../editors/vscode/src/editorIntent.ts"),
        include_str!("../../editors/vscode/src/crossEditorHarness.ts"),
        include_str!("../../editors/vscode/src/extension.ts"),
        include_str!("../../editors/vscode/src/crdtReplica.ts"),
        include_str!("../../editors/vscode/src/ideTerminal.ts"),
        include_str!("../../editors/vscode/src/reliableSyncLiveness.ts"),
        include_str!("../../editors/vscode/src/activationReceipt.ts"),
        include_str!("../../editors/vscode/src/groupLayout.ts"),
        include_str!("../../editors/vscode/src/pluginUpgrade.ts"),
    ];
    const ZED_LSP_SOURCE: &str = include_str!("../../agent-doc-zed-lsp-io/src/lib.rs");
    const ZED_LSP_HANDOFF_SOURCE: &str = include_str!("../../agent-doc-zed-lsp-io/src/handoff.rs");
    const ZED_LSP_INPUT_SOURCE: &str = include_str!("../../agent-doc-zed-lsp-io/src/input.rs");
    const BRIDGE_SESSION_SOURCE: &str = include_str!("../../agent-doc-zed-lsp-io/src/session.rs");
    const BRIDGE_TEXT_SYNC_SOURCE: &str =
        include_str!("../../agent-doc-zed-lsp-io/src/text_sync.rs");
    const BRIDGE_EXTENSIONS_SOURCE: &str =
        include_str!("../../agent-doc-zed-lsp-io/src/extensions.rs");
    const ZED_EXTENSION_SOURCE: &str = include_str!("../../editors/zed/src/agent_doc.rs");
    /// The WASM extension and the `zed-lsp` server it launches: both halves of
    /// the Zed adapter must keep staged capabilities unadvertised.
    const ZED_SOURCES: &[&str] = &[
        ZED_EXTENSION_SOURCE,
        ZED_LSP_SOURCE,
        ZED_LSP_HANDOFF_SOURCE,
        ZED_LSP_INPUT_SOURCE,
        BRIDGE_SESSION_SOURCE,
        BRIDGE_TEXT_SYNC_SOURCE,
        BRIDGE_EXTENSIONS_SOURCE,
    ];
    const ZED_REMOTE_RUNBOOK: &str = include_str!("../../editors/zed/REMOTE.md");
    const ZED_LSP_TREE_STATUS_SOURCE: &str =
        include_str!("../../agent-doc-zed-lsp-io/src/tree_status_action.rs");
    const EDITOR_API: &str = include_str!("../../editors/EDITOR-API.md");
    const EDITOR_PROTOCOL: &str = include_str!("../../editors/editor-protocol.tsv");
    const CONFORMANCE_SCENARIOS: &str = include_str!("../../editors/conformance-scenarios.tsv");
    const CROSS_EDITOR_SIMWORLD: &str = include_str!("../../tests/cross_editor_simworld.rs");
    const EDITOR_CONFORMANCE: &str = include_str!("../../tests/editor_conformance.rs");
    const EDITORS_SPEC: &str = include_str!("../../editors/SPEC.md");
    const VSCODE_MANIFEST: &str = include_str!("../../editors/vscode/package.json");
    const PLUGIN_INSTALL_SOURCE: &str = include_str!("../../src/plugin.rs");
    const VSCODE_REMOTE_SMOKE: &str = "scripts/vscode-remote-smoke.py";
    /// The `agent_doc_editor_derive_json` dispatcher (GH #326).
    const EDITOR_DERIVATION_SOURCE: &str =
        include_str!("../../agent-doc-editor-surface-io/src/lib.rs");

    #[derive(Debug)]
    struct FeatureParity<'a> {
        feature: &'a str,
        core: &'a str,
        jetbrains: &'a str,
        vscode: &'a str,
        zed: &'a str,
        nvim: &'a str,
        emacs: &'a str,
        vim: &'a str,
    }

    fn parity_rows() -> Vec<FeatureParity<'static>> {
        PLUGIN_PARITY
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let columns = line.split('\t').collect::<Vec<_>>();
                assert_eq!(columns.len(), 8, "invalid plugin parity row: {line}");
                FeatureParity {
                    feature: columns[0],
                    core: columns[1],
                    jetbrains: columns[2],
                    vscode: columns[3],
                    zed: columns[4],
                    nvim: columns[5],
                    emacs: columns[6],
                    vim: columns[7],
                }
            })
            .collect()
    }

    fn adapter_sources(adapter: &str) -> &'static [&'static str] {
        match adapter {
            "jetbrains" => JETBRAINS_SOURCES,
            "vscode" => VSCODE_SOURCES,
            "zed" => ZED_SOURCES,
            // The Neovim client names no capability: the bridge advertises
            // the column (`NVIM_LSP_CAPABILITIES`).
            "nvim" => &[],
            // Neither do the Emacs and Vim clients (`EMACS_LSP_CAPABILITIES`,
            // `VIM_LSP_CAPABILITIES`).
            "emacs" | "vim" => &[],
            other => panic!("unknown editor adapter {other}"),
        }
    }

    #[test]
    fn required_capabilities_use_the_lazily_contract_vocabulary() {
        assert_eq!(
            REQUIRED_LAZILY_EDITOR_CAPABILITIES,
            ["operator_text_authority_v1", "lazily_transport_receipts_v1"]
        );
    }

    /// EDITOR-API.md section 3.7 item 1: every bridge kind round-trips
    /// through its `--editor` value, request source, and identity prefix,
    /// and `clientInfo.name` names it when `--editor` is absent.
    #[test]
    fn bridge_editor_kinds_round_trip_their_wire_names() {
        for kind in BridgeEditorKind::ALL {
            assert_eq!(BridgeEditorKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.as_str().parse::<BridgeEditorKind>(), Ok(kind));
            assert_eq!(
                BridgeEditorKind::from_request_source(&kind.request_source()),
                Some(kind)
            );
            assert_eq!(
                BridgeEditorKind::from_request_source(&kind.identity_prefix()),
                Some(kind)
            );
        }
        // Every kind has a `plugin-parity.tsv` column (Vim since P6).
        assert_eq!(BridgeEditorKind::Zed.capabilities(), ZED_LSP_CAPABILITIES);
        assert_eq!(BridgeEditorKind::Nvim.capabilities(), NVIM_LSP_CAPABILITIES);
        assert_eq!(
            BridgeEditorKind::Emacs.capabilities(),
            EMACS_LSP_CAPABILITIES
        );
        assert_eq!(BridgeEditorKind::Vim.capabilities(), VIM_LSP_CAPABILITIES);
        assert_eq!(BridgeEditorKind::Zed.request_source(), "zed_lsp");
        assert_eq!(BridgeEditorKind::Zed.identity_prefix(), "zed-lsp");
        for (client, kind) in [
            ("Zed", BridgeEditorKind::Zed),
            ("Neovim", BridgeEditorKind::Nvim),
            ("Vim", BridgeEditorKind::Vim),
            ("Eglot", BridgeEditorKind::Emacs),
            ("emacs", BridgeEditorKind::Emacs),
        ] {
            assert_eq!(BridgeEditorKind::from_client_name(client), Some(kind));
        }
        for unknown in ["zedless", "jetbrains_plugin", "vscode", "", "zed_lsp_x"] {
            assert_eq!(
                BridgeEditorKind::from_request_source(unknown),
                None,
                "{unknown}"
            );
        }
        assert!("helix".parse::<BridgeEditorKind>().is_err());
    }

    /// EDITOR-API.md section 3.7 item 3: only Zed ships a release-paired
    /// package; every other client's version is informational.
    #[test]
    fn only_zed_pairs_its_client_version_with_the_release() {
        for kind in BridgeEditorKind::ALL {
            let expected = if kind == BridgeEditorKind::Zed {
                BridgeClientVersionPolicy::ReleasePaired
            } else {
                BridgeClientVersionPolicy::Informational
            };
            assert_eq!(kind.version_policy(), expected, "{kind}");
        }
    }

    /// EDITOR-API.md section 3.7 item 2: the declared layout authority wins;
    /// an undeclared bridge request defaults to document only.
    #[test]
    fn layout_authority_follows_the_declaration() {
        use EditorLayoutAuthority::*;
        assert_eq!(
            effective_layout_authority(Some("nvim_lsp"), None),
            DocumentOnly
        );
        assert_eq!(
            effective_layout_authority(Some("vscode_plugin"), None),
            Editor
        );
        assert_eq!(effective_layout_authority(None, None), Editor);
        assert_eq!(
            effective_layout_authority(Some("zed_lsp"), Some("frontend_measured")),
            FrontendMeasured
        );
        assert_eq!(
            effective_layout_authority(Some("jetbrains_plugin"), Some("document_only")),
            DocumentOnly
        );
        assert_eq!(
            effective_layout_authority(None, Some("future")),
            Other("future".into())
        );
        assert_eq!(
            editor_route_document_only_reason(Some("jetbrains_plugin"), Some("document_only")),
            Some(DocumentOnlyRoutingReason::DeclaredDocumentOnly)
        );
        assert_eq!(
            editor_route_document_only_reason(Some("emacs_lsp"), Some(" ")),
            Some(DocumentOnlyRoutingReason::BridgeExposesNoLayout)
        );
    }

    #[test]
    fn supported_surface_adapters_bridge_visible_membership_into_the_reactive_graph() {
        let jetbrains_listener = JETBRAINS_SOURCES
            .iter()
            .find(|source| source.contains("class EditorTabSyncListener"))
            .expect("JetBrains editor-surface source");
        let vscode_extension = VSCODE_SOURCES
            .iter()
            .find(|source| source.contains("function requestSurfaceObservation"))
            .expect("VS Code editor-surface source");

        assert!(
            jetbrains_listener
                .contains("override fun fileOpened(source: FileEditorManager, file: VirtualFile)"),
            "JetBrains must observe visible membership that completes after startup layout seeding",
        );
        assert!(
            jetbrains_listener.contains("authority = ObservationAuthority.FileOpened")
                && jetbrains_listener.contains("preferredFile = file"),
            "JetBrains file-open events must retain the opened file in the shared surface source",
        );
        assert!(
            vscode_extension.contains("vscode.window.onDidChangeVisibleTextEditors"),
            "VS Code must observe visible membership changes",
        );
        assert!(
            JETBRAINS_SOURCES
                .iter()
                .any(|source| source.contains("editor_surface_observe"))
                && VSCODE_SOURCES
                    .iter()
                    .any(|source| source.contains("editor_surface_observe")),
            "supported adapters must feed the controller-owned editor-surface graph",
        );
    }

    #[test]
    fn bounded_editor_splice_peers_preserve_host_causality() {
        let jetbrains_manager = JETBRAINS_SOURCES
            .iter()
            .find(|source| source.contains("class CrdtReplicaManager"))
            .expect("JetBrains CRDT manager source");
        let vscode_manager = VSCODE_SOURCES
            .iter()
            .find(|source| source.contains("class CrdtReplicaManager"))
            .expect("VS Code CRDT manager source");
        let vscode_extension = VSCODE_SOURCES
            .iter()
            .find(|source| source.contains("e.contentChanges.map"))
            .expect("VS Code document-event source");

        assert!(
            jetbrains_manager.contains("offsetUtf16 = event.offset")
                && jetbrains_manager.contains("oldFragment = oldFragment")
                && jetbrains_manager.contains("newFragment = newFragment")
                && jetbrains_manager
                    .contains("prepareLocalEditorEditsUtil(beforeShadow, currentEdits)")
                && jetbrains_manager.contains("isDocumentUnsaved(event.document)"),
            "JetBrains must publish exact dirty DocumentEvent splices",
        );
        let jetbrains_forward = jetbrains_manager
            .split_once("private fun forwardLocalEditsFromShadow(")
            .expect("JetBrains local splice forwarder")
            .1
            .split_once("fun requestRemoteDrain(")
            .expect("JetBrains local splice forwarder boundary")
            .0;
        assert!(
            !jetbrains_forward.contains("tryReadDocumentText(document)")
                && !jetbrains_forward.contains("coalescedLocalEditUtil(beforeText, editorText)"),
            "JetBrains ordinary local mutation must not widen to a whole-buffer diff",
        );
        assert!(
            vscode_extension.contains("rangeOffset: change.rangeOffset")
                && vscode_extension.contains("rangeLength: change.rangeLength")
                && vscode_manager.contains("applyReplicaTextChange(oldText, change)")
                && vscode_manager.contains("advanceNonOperatorProjectionEpoch(filePath)"),
            "VS Code must preserve bounded contentChanges and fence non-operator epochs",
        );
    }

    #[test]
    fn native_save_receipts_preserve_editor_authority_across_targets() {
        let jetbrains_manager = JETBRAINS_SOURCES
            .iter()
            .find(|source| source.contains("class CrdtReplicaManager"))
            .expect("JetBrains CRDT manager source");
        let vscode_extension = VSCODE_SOURCES
            .iter()
            .find(|source| source.contains("onDidSaveTextDocument"))
            .expect("VS Code save-event source");
        let jetbrains_receipt = jetbrains_manager
            .split_once("private fun projectNativeSaveReceipt(")
            .expect("JetBrains native-save receipt")
            .1
            .split_once("private fun reconcileRemotePersistence(")
            .expect("JetBrains native-save receipt boundary")
            .0;
        let vscode_receipt = vscode_extension
            .split_once("private async projectNativeSaveReceipt(")
            .expect("VS Code native-save receipt")
            .1
            .split_once("private startSocketListener(")
            .expect("VS Code native-save receipt boundary")
            .0;

        assert!(
            jetbrains_manager.contains("VirtualFileManager.VFS_CHANGES")
                && jetbrains_manager.contains("projectNativeSaveReceipt")
                && jetbrains_manager.contains("readRawDiskText(filePath) != visibleText"),
            "JetBrains must settle a deferred File Cache Conflict from the exact native-save event",
        );
        assert!(
            vscode_extension.contains("onDidSaveTextDocument")
                && vscode_extension.contains("projectNativeSaveReceipt")
                && vscode_extension.contains("diskText !== visibleText"),
            "VS Code must settle a deferred file conflict from the exact native-save event",
        );
        assert!(
            ZED_LSP_SOURCE.contains("Some(\"textDocument/didSave\")")
                && ZED_LSP_SOURCE.contains("document.replica.text() != document.shadow")
                && ZED_LSP_SOURCE.contains("disk_text != document.shadow"),
            "Zed must publish didSave only for exact editor, replica, and disk state",
        );
        for source in [jetbrains_receipt, vscode_receipt, ZED_LSP_SOURCE] {
            assert!(
                !source.contains("reloadFromDisk("),
                "native-save settlement must never replace editor authority from disk",
            );
        }
    }

    #[test]
    fn plugin_feature_conformance_selects_only_supported_peers() {
        let rows = parity_rows();
        let known_features = [
            OPERATOR_TEXT_AUTHORITY_CAPABILITY,
            LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
            BOUNDED_EDITOR_SPLICES_CAPABILITY,
            TYPED_EDITOR_INTENTS_CAPABILITY,
            LOSSLESS_TREE_CRDT_CAPABILITY,
            PEER_REPLICA_PULL_CAPABILITY,
            "native_hot_reload_generation_v1",
            CROSS_EDITOR_NATIVE_HARNESS_CAPABILITY,
            CONTROLLER_REBOOT_SELF_HEAL_CAPABILITY,
            IDE_HOSTED_TMUX_CAPABILITY,
        ];
        assert_eq!(
            rows.iter().map(|row| row.feature).collect::<Vec<_>>(),
            known_features,
            "the parity matrix must cover the shared Rust capability vocabulary in contract order",
        );

        for row in rows {
            let adapters = [
                ("jetbrains", row.jetbrains),
                ("vscode", row.vscode),
                ("zed", row.zed),
                ("nvim", row.nvim),
                ("emacs", row.emacs),
                ("vim", row.vim),
            ];
            if row.core == "required" {
                assert!(
                    matches!(row.jetbrains, "supported" | "conditional"),
                    "JetBrains must implement or conditionally host required capability {}",
                    row.feature,
                );
                assert!(
                    matches!(row.vscode, "supported" | "conditional"),
                    "VS Code must implement or conditionally host required capability {}",
                    row.feature,
                );
            } else {
                assert_eq!(
                    row.core, "optional",
                    "invalid core state for {}",
                    row.feature
                );
            }

            let selected = adapters
                .iter()
                .filter(|(_, state)| matches!(*state, "supported" | "conditional"))
                .map(|(adapter, _)| *adapter)
                .collect::<Vec<_>>();
            assert!(
                !selected.is_empty()
                    || row.core == "optional"
                        && adapters
                            .iter()
                            .all(|(_, state)| matches!(*state, "staged" | "not_applicable")),
                "feature {} needs a conformance peer unless every adapter is explicitly staged",
                row.feature,
            );

            for (adapter, state) in adapters {
                // `not_applicable` is a decision, not a pending port: the
                // capability does not fit how that editor is hosted. Like
                // `staged`, it never advertises the capability.
                assert!(
                    matches!(
                        state,
                        "supported" | "conditional" | "staged" | "not_applicable"
                    ),
                    "invalid {adapter} state {state} for {}",
                    row.feature,
                );
                // A bridge kind advertises the typed list its registration
                // sends; the native adapters spell each token in source.
                let advertised = adapter_sources(adapter)
                    .iter()
                    .any(|source| source.contains(row.feature))
                    || BridgeEditorKind::parse(adapter)
                        .is_some_and(|kind| kind.capabilities().contains(&row.feature));
                match state {
                    "supported" | "conditional" => assert!(
                        advertised,
                        "{adapter} is selected for {} conformance but does not advertise it",
                        row.feature,
                    ),
                    "staged" => assert!(
                        !advertised,
                        "{adapter} advertises staged capability {} before parity is complete",
                        row.feature,
                    ),
                    "not_applicable" => assert!(
                        !advertised,
                        "{adapter} advertises capability {}, which is not applicable to it",
                        row.feature,
                    ),
                    _ => unreachable!(),
                }
            }
        }
    }

    /// `editors/SPEC.md` § 13 rows, keyed by host, as `[host, runs, upgrade,
    /// proof, layout, status]` cells.
    fn frontend_backend_matrix() -> Vec<Vec<&'static str>> {
        let section = EDITORS_SPEC
            .split_once("## 13. Frontend/Backend Architecture Parity")
            .expect("editors/SPEC.md must keep the frontend/backend parity section")
            .1;
        section
            .lines()
            .skip_while(|line| !line.starts_with("| Host |"))
            .take_while(|line| line.starts_with('|'))
            .skip(2)
            .map(|line| {
                let cells = line
                    .trim_matches('|')
                    .split(" | ")
                    .map(str::trim)
                    .collect::<Vec<_>>();
                assert_eq!(
                    cells.len(),
                    6,
                    "invalid frontend/backend matrix row: {line}"
                );
                cells
            })
            .collect()
    }

    #[test]
    fn frontend_backend_matrix_matches_adapter_facts() {
        let rows = frontend_backend_matrix();
        assert_eq!(
            rows.iter().map(|row| row[0]).collect::<Vec<_>>(),
            [
                "JetBrains classic (242-261, local IDE)",
                "JetBrains split mode (exact 262 / exact 263)",
                "VS Code local",
                "VS Code on Coder / remote",
                "Zed local",
                "Zed remote",
                "Neovim",
            ],
            "the matrix must cover every editor host in a fixed order",
        );
        let row = |host: &str| {
            rows.iter()
                .find(|row| row[0].starts_with(host))
                .unwrap_or_else(|| panic!("missing matrix row {host}"))
        };

        // The status column repeats `plugin-parity.tsv`; it never declares one.
        let hot_reload = parity_rows()
            .into_iter()
            .find(|row| row.feature == "native_hot_reload_generation_v1")
            .expect("plugin-parity.tsv must declare native hot reload");
        for (host, status) in [
            ("JetBrains classic", hot_reload.jetbrains),
            ("VS Code local", hot_reload.vscode),
            ("Zed local", hot_reload.zed),
        ] {
            assert!(
                row(host)[5].contains(&format!("native hot reload {status}")),
                "{host} must repeat native_hot_reload_generation_v1={status} from plugin-parity.tsv",
            );
        }

        // Each gap the matrix states is pinned to the adapter source, so closing
        // the gap fails here until the matrix is updated in the same change.
        let declares_kind = VSCODE_MANIFEST.contains("\"extensionKind\"");
        let declares_workspace =
            VSCODE_MANIFEST.contains("\"extensionKind\": [\n    \"workspace\"\n  ]");
        assert_eq!(
            row("VS Code on Coder")[1].contains("`extensionKind` undeclared"),
            !declares_kind,
            "the VS Code remote row must match package.json's extensionKind declaration",
        );
        assert_eq!(
            row("VS Code on Coder")[1].contains("`\"extensionKind\": [\"workspace\"]`"),
            declares_workspace,
            "the VS Code remote row must match package.json's workspace-only placement",
        );
        let vscode = VSCODE_SOURCES.concat();
        assert_eq!(
            row("VS Code local")[3].contains("`role=workspace`"),
            vscode.contains(
                "activation_receipt: currentWorkspaceActivationReceipt(nativeActivationFacts())"
            ),
            "the VS Code proof cell must match whether the registration carries its receipt",
        );
        assert_eq!(
            row("VS Code on Coder")[2].contains("does not probe `code-server`"),
            !PLUGIN_INSTALL_SOURCE.contains("VsCodeInstallTarget::cli(\"code-server\")"),
            "the VS Code remote upgrade cell must match whether install probes code-server",
        );
        assert_eq!(
            row("VS Code on Coder")[2].contains("Remote-SSH server under `~/.vscode-server`"),
            PLUGIN_INSTALL_SOURCE.contains("\".vscode-server\",")
                && PLUGIN_INSTALL_SOURCE.contains("\"--extensions-dir\""),
            "the VS Code remote upgrade cell must match whether install reaches the Remote-SSH server",
        );
        assert_eq!(
            row("VS Code on Coder")[2].contains("Coder's `vscode-web` module"),
            PLUGIN_INSTALL_SOURCE.contains("\"/tmp/vscode-web/bin/code-server\""),
            "the VS Code remote upgrade cell must match whether install reaches Coder's vscode-web",
        );
        assert_eq!(
            row("VS Code on Coder")[2].contains("running `serve-local` servers"),
            PLUGIN_INSTALL_SOURCE.contains("running_vscode_web_serves(Path::new(\"/proc\"))"),
            "the VS Code remote upgrade cell must match whether install reads running vscode-web servers",
        );
        let smoke_script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(VSCODE_REMOTE_SMOKE)
            .is_file();
        assert_eq!(
            row("VS Code on Coder")[5].contains(&format!("`{VSCODE_REMOTE_SMOKE}`")),
            smoke_script,
            "the VS Code remote status must name the remote smoke test only while it exists",
        );
        assert_eq!(
            row("VS Code on Coder")[5].contains("no remote smoke test"),
            !smoke_script,
            "the VS Code remote status must not claim a missing smoke test",
        );
        assert_eq!(
            row("VS Code local")[4].contains("hard-coded to horizontal"),
            vscode.contains("const orientation: 'h' | 'v' = 'h';"),
            "the VS Code layout cell must match the split-orientation capture",
        );
        let measures_layout =
            vscode.contains("executeCommand<EditorGroupLayout>('vscode.getEditorLayout')");
        assert_eq!(
            row("VS Code local")[4].contains("`vscode.getEditorLayout` measures the grid"),
            measures_layout,
            "the VS Code layout cell must match whether getEditorLayout is captured",
        );
        assert_eq!(
            row("VS Code local")[4].contains("`vscode.getEditorLayout` command is unused"),
            !measures_layout,
            "the VS Code layout cell must match whether getEditorLayout is captured",
        );
        // `#vscodeupgradelayout`: the grouping rules are a native derivation
        // only while the extension asks `agent_doc_editor_derive_json` for one.
        let native_grouping = vscode.contains("GROUP_LAYOUT_DERIVATION = 'editor_group_layout'")
            && vscode.contains("lib.func('agent_doc_editor_derive_json'")
            && EDITOR_DERIVATION_SOURCE.contains("\"editor_group_layout\" => {");
        assert_eq!(
            row("VS Code local")[4].contains("native `editor_group_layout` derivation"),
            native_grouping,
            "the VS Code layout cell must match whether the grouping rules are native",
        );
        assert_eq!(
            row("VS Code local")[4].contains("not a native derivation"),
            !native_grouping,
            "the VS Code layout cell must match whether the grouping rules are native",
        );
        // The stale-VSIX check reads the extension's own extensions directory.
        let detects_stale_vsix = vscode.contains("path.join(extensionsDir, 'extensions.json')")
            && vscode.contains("staleExtensionVerdict(running, installedExtension(");
        assert_eq!(
            row("VS Code local")[3].contains("is not detected"),
            !detects_stale_vsix,
            "the VS Code proof cell must match whether a stale VSIX is detected",
        );
        assert_eq!(
            row("VS Code local")[3].contains("extensions directory's `extensions.json`"),
            detects_stale_vsix,
            "the VS Code proof cell must match whether a stale VSIX is detected",
        );
        let offers_remote_reload = vscode.contains("command: 'workbench.action.reloadWindow'")
            && vscode.contains("needsWindowReload(host.remoteName");
        assert_eq!(
            row("VS Code on Coder")[3].contains("offered only Reload Window"),
            detects_stale_vsix && offers_remote_reload,
            "the VS Code remote proof cell must match the remote reload prompt",
        );

        // Zed (`#zedparity`). Identity: the registration names the editor.
        let registers_identity = [
            "\"editor_kind\": kind.as_str(),",
            "\"editor_version\": editor_version,",
            "BridgeEditorKind::Zed => std::env::var(ZED_EXTENSION_VERSION_ENV).ok(),",
            "\"editor_binary_version\": env!(\"CARGO_PKG_VERSION\"),",
            "\"capabilities\": kind.capabilities(),",
            "\"layout_authority\": DOCUMENT_ONLY_LAYOUT_AUTHORITY,",
        ]
        .iter()
        .all(|field| ZED_LSP_SOURCE.contains(field));
        assert_eq!(
            row("Zed local")[3].contains("registration carries `editor_kind` (`zed`)"),
            registers_identity,
            "the Zed proof cell must match the zed-lsp registration payload",
        );
        assert!(
            ZED_EXTENSION_SOURCE.contains("\"AGENT_DOC_ZED_EXTENSION_VERSION\"")
                && ZED_LSP_SOURCE.contains(
                    "ZED_EXTENSION_VERSION_ENV: &str = \"AGENT_DOC_ZED_EXTENSION_VERSION\""
                ),
            "the extension must hand zed-lsp the extension version it registers",
        );
        // The advertised capability list is the `zed` column of plugin-parity.tsv.
        let zed_selected = parity_rows()
            .into_iter()
            .filter(|row| matches!(row.zed, "supported" | "conditional"))
            .map(|row| row.feature)
            .collect::<Vec<_>>();
        assert_eq!(
            ZED_LSP_CAPABILITIES, zed_selected,
            "ZED_LSP_CAPABILITIES must graduate with the zed column of plugin-parity.tsv",
        );
        assert_eq!(BridgeEditorKind::Zed.capabilities(), ZED_LSP_CAPABILITIES);
        let nvim_selected = parity_rows()
            .into_iter()
            .filter(|row| matches!(row.nvim, "supported" | "conditional"))
            .map(|row| row.feature)
            .collect::<Vec<_>>();
        assert_eq!(
            NVIM_LSP_CAPABILITIES, nvim_selected,
            "NVIM_LSP_CAPABILITIES must graduate with the nvim column of plugin-parity.tsv",
        );
        let emacs_selected = parity_rows()
            .into_iter()
            .filter(|row| matches!(row.emacs, "supported" | "conditional"))
            .map(|row| row.feature)
            .collect::<Vec<_>>();
        assert_eq!(
            EMACS_LSP_CAPABILITIES, emacs_selected,
            "EMACS_LSP_CAPABILITIES must graduate with the emacs column of plugin-parity.tsv",
        );
        let vim_selected = parity_rows()
            .into_iter()
            .filter(|row| matches!(row.vim, "supported" | "conditional"))
            .map(|row| row.feature)
            .collect::<Vec<_>>();
        assert_eq!(
            VIM_LSP_CAPABILITIES, vim_selected,
            "VIM_LSP_CAPABILITIES must graduate with the vim column of plugin-parity.tsv",
        );
        assert_eq!(
            row("Zed local")[3].contains("`capabilities` (none: every Zed capability is staged)"),
            zed_selected.is_empty(),
            "the Zed proof cell must match the advertised capability list",
        );

        // Binary pickup: the in-place handoff and its restart-prompt fallback.
        let hands_over = ZED_LSP_SOURCE.contains("fn pick_up_replaced_binary(")
            && ZED_LSP_SOURCE.contains("handoff::exec_replacement(&candidate, &path)")
            && ZED_LSP_SOURCE.contains("\"window/showMessage\"")
            && ZED_LSP_HANDOFF_SOURCE.contains("pub(crate) fn probe_replacement(");
        assert_eq!(
            row("Zed local")[2].contains("picked up by an in-place handoff"),
            hands_over,
            "the Zed upgrade cell must match zed-lsp's binary pickup",
        );
        assert_eq!(
            row("Zed remote")[2].contains("including the in-place handoff"),
            hands_over,
            "the Zed remote upgrade cell must match zed-lsp's binary pickup",
        );

        // Layout: routing follows the declared layout authority. An
        // undeclared bridge source (every Zed source today) defaults to
        // document only; a declaration wins whatever the source is named.
        let document_only = ["zed", "zed_lsp", "zed-lsp"]
            .iter()
            .all(|source| editor_route_document_only_reason(Some(source), None).is_some())
            && ["jetbrains_plugin", "vscode", "zedless"]
                .iter()
                .all(|source| editor_route_document_only_reason(Some(source), None).is_none())
            && editor_route_document_only_reason(Some("vscode"), Some("document_only")).is_some();
        assert!(
            document_only,
            "undeclared bridge sources and declared document-only routes route by document only"
        );
        assert!(
            row("Zed local")[4].contains("routes Zed by document only")
                && row("Zed local")[4].contains("`controller_editor_route_document_only`")
                && row("Zed remote")[4].contains("document-only routing"),
            "both Zed layout cells must state document-only routing",
        );
        assert!(
            ZED_LSP_SOURCE.contains("\"layout_authority\": DOCUMENT_ONLY_LAYOUT_AUTHORITY,"),
            "zed-lsp must declare the document-only layout authority",
        );

        // Remote: qualified only once the runbook records a real remote run.
        let remote_recorded = ZED_REMOTE_RUNBOOK
            .lines()
            .skip_while(|line| !line.starts_with("## Record"))
            .any(|line| line.starts_with('|') && line.contains("remote **qualified**"));
        assert_eq!(
            row("Zed remote")[5].contains("not qualified"),
            !remote_recorded,
            "the Zed remote status must match the qualification record in editors/zed/REMOTE.md",
        );
        assert!(
            row("Zed remote")[5].contains("`editors/zed/REMOTE.md`")
                && row("Zed remote")[5].contains("`scripts/zed_remote_qualify.py`"),
            "the Zed remote status must point at its runbook and scripted check",
        );
    }

    fn manifest_rows(manifest: &'static str, width: usize) -> Vec<Vec<&'static str>> {
        manifest
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let columns = line.split('\t').collect::<Vec<_>>();
                assert_eq!(columns.len(), width, "invalid manifest row: {line}");
                assert!(
                    columns.iter().all(|column| !column.trim().is_empty()),
                    "empty manifest cell: {line}",
                );
                columns
            })
            .collect()
    }

    /// The bridge sources a `shipped` protocol message must be handled in.
    const BRIDGE_SOURCES: &[&str] = &[
        ZED_LSP_SOURCE,
        ZED_LSP_INPUT_SOURCE,
        ZED_LSP_HANDOFF_SOURCE,
        ZED_LSP_TREE_STATUS_SOURCE,
        BRIDGE_SESSION_SOURCE,
        BRIDGE_TEXT_SYNC_SOURCE,
        BRIDGE_EXTENSIONS_SOURCE,
    ];

    /// `editors/editor-protocol.tsv` is the machine-readable message list of
    /// `editors/EDITOR-API.md` § 3. A `shipped` row must be handled by the
    /// bridge today; a `proposed` row must not be, so the manifest cannot
    /// claim a message the bridge lacks or hide one it already speaks.
    #[test]
    fn editor_protocol_manifest_matches_the_bridge_and_the_design() {
        let rows = manifest_rows(EDITOR_PROTOCOL, 6);
        assert!(!rows.is_empty(), "editor-protocol.tsv has no rows");
        let mut seen = std::collections::BTreeSet::new();
        for row in rows {
            let [message, direction, kind, requirement, status, section] = row[..] else {
                unreachable!();
            };
            assert!(seen.insert(message), "duplicate protocol message {message}");
            assert!(
                matches!(direction, "editor->bridge" | "bridge->editor"),
                "invalid direction {direction} for {message}",
            );
            assert!(
                matches!(kind, "request" | "notification"),
                "invalid kind {kind} for {message}",
            );
            assert!(
                matches!(requirement, "required" | "optional"),
                "invalid requirement {requirement} for {message}",
            );
            assert!(
                EDITOR_API.contains(&format!("### {section} ")),
                "{message} names EDITOR-API.md section {section}, which does not exist",
            );
            assert!(
                EDITOR_API.contains(message),
                "{message} is in editor-protocol.tsv but not described in EDITOR-API.md",
            );
            let quoted = format!("\"{message}\"");
            let handled = BRIDGE_SOURCES.iter().any(|source| source.contains(&quoted));
            match status {
                "shipped" => assert!(
                    handled,
                    "{message} is marked shipped but the bridge does not handle it",
                ),
                "proposed" => {
                    assert!(
                        message.starts_with("agent-doc/"),
                        "proposed message {message} must use the agent-doc/ namespace",
                    );
                    assert!(
                        !handled,
                        "{message} is handled by the bridge; mark it shipped",
                    );
                }
                other => panic!("invalid status {other} for {message}"),
            }
        }
    }

    /// `editors/conformance-scenarios.tsv` is the scenario list of
    /// `editors/EDITOR-API.md` § 5. Every capability must be a parity row and
    /// every evidence cell must name a test that exists.
    #[test]
    fn conformance_scenario_manifest_names_real_capabilities_and_tests() {
        let features = parity_rows()
            .into_iter()
            .map(|row| row.feature)
            .collect::<std::collections::BTreeSet<_>>();
        let rows = manifest_rows(CONFORMANCE_SCENARIOS, 6);
        assert!(!rows.is_empty(), "conformance-scenarios.tsv has no rows");
        let mut ids = std::collections::BTreeSet::new();
        let mut required = 0;
        for row in rows {
            let [
                id,
                requirement,
                capability,
                native_evidence,
                bridge_evidence,
                _summary,
            ] = row[..]
            else {
                unreachable!();
            };
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "scenario id {id} must be snake_case",
            );
            assert!(ids.insert(id), "duplicate scenario {id}");
            assert!(
                EDITOR_API.contains(&format!("`{id}`")),
                "scenario {id} is not described in EDITOR-API.md",
            );
            match requirement {
                "required" => required += 1,
                "optional" => {}
                other => panic!("invalid requirement {other} for {id}"),
            }
            assert!(
                capability == "-" || features.contains(capability),
                "scenario {id} names {capability}, which is not a plugin-parity.tsv feature",
            );
            for evidence in [native_evidence, bridge_evidence] {
                if evidence == "-" {
                    continue;
                }
                let (source, test) = evidence.split_once("::").unwrap_or_else(|| {
                    panic!("evidence {evidence} for {id} is not <source>::<test>")
                });
                // A `conformance` case is a plain function of the L1 runner
                // (`fn <id>(run: &Run)`), which itself checks that each row's
                // cell matches its typed disposition.
                let (text, signature) = match source {
                    "simworld" => (CROSS_EDITOR_SIMWORLD, format!("fn {test}()")),
                    "zed_lsp" => (ZED_LSP_SOURCE, format!("fn {test}()")),
                    "zed_lsp_tree_status" => (ZED_LSP_TREE_STATUS_SOURCE, format!("fn {test}()")),
                    "conformance" => {
                        assert_eq!(
                            test, id,
                            "scenario {id} must cite its own L1 runner case, not {evidence}",
                        );
                        (EDITOR_CONFORMANCE, format!("fn {test}(run: &Run)"))
                    }
                    other => panic!("unknown evidence source {other} for {id}"),
                };
                assert!(
                    text.contains(&signature),
                    "scenario {id} cites {evidence}, but that test does not exist",
                );
            }
        }
        assert!(
            required > 0,
            "the suite needs at least one required scenario"
        );

        // Every scenario bullet in § 5.2 is a manifest row.
        let section = EDITOR_API
            .lines()
            .skip_while(|line| !line.starts_with("### 5.2"))
            .skip(1)
            .take_while(|line| !line.starts_with("### "));
        for line in section {
            for token in line.split('`').skip(1).step_by(2) {
                let looks_like_id = token.contains('_')
                    && token
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
                if looks_like_id && !token.starts_with("agent_doc_") && !token.ends_with("_v1") {
                    assert!(
                        ids.contains(token),
                        "EDITOR-API.md § 5.2 names scenario {token}, which is not in the manifest",
                    );
                }
            }
        }
    }
}
