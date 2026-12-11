//! GPUI adapter for the editor core. Only visible lines plus bounded overscan are rendered.

// Some GPUI assertion macro expansions report their source span in `core`; retain
// the layout module's exact-comparison policy at the crate boundary for that case.
#![allow(
    clippy::float_cmp,
    reason = "GPUI geometry assertions require exact comparisons and macro expansion cannot be scoped to the call site"
)]

mod actions;
mod body_font;
mod capture;
mod clipboard;
mod clipboard_image;
mod color;
pub mod context_menu;
mod icons;
mod ink;
mod ink_flow;
mod input;
mod input_mode;
#[cfg(any(feature = "instrument", feature = "timing-probe"))]
mod instrument;
mod line;
mod mermaid;
pub mod onedrive_graph;
mod onedrive_link;
mod onedrive_share;
mod paper_texture;
mod proxy_secret;
mod ranges;
mod reduce_motion;
mod shape;
mod short_text_input;

mod theme;
mod view;

pub use actions::register_key_bindings;
pub use icons::{AppAssets, WorkFolderIcons};
#[cfg(feature = "instrument")]
pub use instrument::InstrumentationConfig;
pub use onedrive_graph::{GraphHttp, GraphHttpReply};
pub use proxy_secret::{OsProxyCredentialStore, ProxySecretWriter, SecretStoreError};
pub use view::run_link_call;
pub use view::{
    AiLifecycle, AiResume, AppUpdateController, AppUpdatePhase, AppUpdateSnapshot, EditorView,
    ExplorerRepairScope, ExternalOpenGuard, ExternalOpenOutcome, ExternalOpenQueue, LinkCall, LinkWindow, NetworkSettingsApplier, PreparedUpdate, RestartBlocker, RestartObservation,
    RestartPreparation, RestartTicketFile, RestartTicketSnapshot, SharedExternalOpenQueue, VoiceChannelController, VoiceToggle, WhisparrotLinkController,
};

/// Tracks the settings component setup once per GPUI application.
pub(crate) struct ComponentsInitialized;
impl gpui::Global for ComponentsInitialized {}

/// Initializes GPUI components used by the file tabs and settings screen.
pub fn init_components(cx: &mut gpui::App) {
    if cx.has_global::<ComponentsInitialized>() {
        return;
    }
    gpui_component::init(cx);
    cx.set_global(ComponentsInitialized);
}
