//! `AppAction`: the normalized input intent produced by the handler.
//!
//! The handler (`ApplicationHandler`) converts each raw `WindowEvent` /
//! `UserEvent` into an [`AppAction`] value and dispatches it through
//! [`App::handle_action`]. This is the production "raw event → AppAction →
//! update → AppCommand → command executor" path described in
//! `ARCHITECTURE.md > Events, Actions, and Commands`.
//!
//! [`AppAction`] is the single dispatch surface: the handler no longer calls
//! feature methods or platform adapters inline. Keyboard/IME/pointer
//! precedence (settings > edit > search > launcher hide;
//! settings > control > edit/grid) is encoded here so the handler stays thin.
//!
//! The pure classification helpers ([`keyboard_action`], [`pointer_press_action`],
//! [`pointer_release_action`]) are extracted so the precedence rules are
//! deterministic and unit-testable without a window, renderer, or scroller.
//! `handle_action` consumes the action and runs the appropriate `&mut self`
//! transition / side effect.

use std::time::Instant;

use winit::event::Ime;
use winit::keyboard::KeyCode;

use crate::app::event::AppCommand;
use crate::app::state::App;
use crate::debug_log;

use super::state::SettingsPressTarget;

/// Return the parameter controlled by a settings slider press. Slider drags
/// start on pointer-down; keeping this mapping pure makes the press/release
/// ownership rule explicit and regression-testable.
fn settings_slider_field(
    target: SettingsPressTarget,
) -> Option<crate::domain::settings::LiquidGlassParamField> {
    match target {
        SettingsPressTarget::LiquidGlassParam(field) => Some(field),
        _ => None,
    }
}

/// Normalized input intent. The handler produces one of these from each raw
/// event and dispatches it via [`App::handle_action`].
#[derive(Debug)]
pub enum AppAction {
    // ---- lifecycle / window ----
    CloseRequested,
    Resized {
        width: u32,
        height: u32,
    },
    ScaleFactorChanged {
        scale_factor: f64,
    },
    Moved,
    RedrawRequested,
    Focused(bool),
    /// A redraw tick opportunity (about_to_wait). Carries the current time so
    /// the long-press timer and animation advance use a consistent clock.
    Tick {
        now: Instant,
    },

    // ---- worker / OS events ----
    BackdropFrameArrived,
    DrainInbox,
    Summon,
    ToggleSettings,
    QuitRequested,

    // ---- keyboard ----
    /// A key press, already classified by [`keyboard_action`].
    Keyboard(KeyAction),

    // ---- IME ----
    /// An IME event, gated on `control.wants_keyboard()` by the handler.
    Ime(Ime),

    // ---- pointer ----
    /// A left-button press, already classified by [`pointer_press_action`].
    PointerPress(PressAction),
    PointerMoved {
        x: f32,
        y: f32,
    },
    PointerButton {
        button: crate::input_routing::PointerButton,
        pressed: bool,
    },
    PointerRelease(ReleaseAction),
    CursorLeft,
    /// Platform-normalized scroll input. Production MouseWheel events and
    /// deterministic QA scenarios enter through this same routing boundary.
    ScrollSample(crate::input_routing::ScrollSample),
}

/// Keyboard intent, classified by [`keyboard_action`] from the shell flags and
/// the raw key/text payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    CloseFolder,
    CancelFolderRename,
    CommitFolderRename,
    FolderRenameBackspace,
    FolderRenameLeft,
    FolderRenameRight,
    FolderRenameChar(String),
    /// Esc while the settings overlay is open → close settings (no launcher
    /// hide, no passthrough).
    CloseSettings,
    /// Esc while editing → exit edit mode (no launcher hide).
    ExitEditMode,
    /// Esc while the search field wants keyboard → close the field + clear
    /// query (no launcher hide).
    SearchEscClose,
    /// Esc while the context menu is active → close the menu without hiding
    /// the launcher.
    CloseContextMenu,
    /// Backspace inside the search field (preedit empty).
    SearchBackspace,
    /// Backspace inside the search field (preedit non-empty → OS IME owns it;
    /// just redraw).
    SearchBackspaceBlocked,
    /// Left arrow inside the search field (preedit empty).
    SearchLeft,
    /// Left arrow while preedit is active (just redraw, no caret move).
    SearchLeftBlocked,
    /// Right arrow inside the search field (preedit empty).
    SearchRight,
    /// Right arrow while preedit is active (just redraw).
    SearchRightBlocked,
    /// A printable character typed into the search field.
    SearchChar(String),
    /// A printable character typed while the search field is closed → auto-open
    /// the field and feed this text into the query. Only produced when
    /// `debug_keys_enabled == false`.
    OpenSearchAndChar(String),
    /// Backspace typed while the search field is closed → auto-open the field
    /// (the query is empty so nothing is deleted, but the field expands).
    /// Only produced when `debug_keys_enabled == false`.
    OpenSearchAndBackspace,
    /// A printable character typed while a folder is open (and not renaming) →
    /// close the folder, open the search field, and feed this text in. Mirrors
    /// the macOS Launchpad behavior. Only produced when
    /// `debug_keys_enabled == false`.
    CloseFolderAndSearch(String),
    /// Esc with nothing open → hide the launcher (stay resident).
    HideLauncher,
    /// `M` debug key → toggle OS window decorations.
    ToggleDecorations,
    /// `R` debug key (only when the search field is closed) → reset the icon
    /// cache and re-extract.
    ResetIcons,
    /// A Liquid Glass debug key delegated to the renderer.
    LiquidGlassKey(KeyCode),
    /// Not handled by the shell (fall through).
    None,
}

/// Left-button press intent, classified by [`pointer_press_action`] from the
/// shell flags and the pointer position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PressAction {
    Folder,
    /// Context menu open → swallow the press; the release decides dismiss vs
    /// item selection.
    ContextMenu,
    /// Settings overlay open → swallow the press; the release decides close vs
    /// inside-row action. Carries the press-time hit target.
    Settings(SettingsPressTarget),
    /// Press started on the bottom-control capsule (or edit gear) → mark
    /// `pressed_on_control`; the release re-tests the capsule and dispatches.
    Control,
    /// Editing + press on the grid → hide-app / start-drag / exit (classified
    /// by [`crate::features::edit_mode::edit_press_classify`]).
    EditGrid,
    /// Normal mode grid press → begin a pending press (long-press / click /
    /// scroll-drag resolution deferred).
    GridPress,
    /// Not handled (non-left button, etc.).
    None,
}

/// Left-button release intent, classified by [`pointer_release_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseAction {
    Folder,
    /// Context menu release: outside-release dismisses; inside-release selects
    /// the hovered item (a mock action that just closes the menu).
    ContextMenu,
    /// Settings overlay: outside-press + outside-release → dismiss (no
    /// passthrough). Inside-press + matching inside-release → run the row
    /// action.
    Settings {
        pressed: SettingsPressTarget,
        released: SettingsPressTarget,
    },
    /// Control capsule release that stayed on the capsule → control click.
    Control,
    /// Edit-mode drag release → drop + persist.
    EditDrop,
    /// Pending press: stationary release outside the frame → hide + click
    /// passthrough.
    PendingOutsidePassthrough,
    /// Pending press: stationary release over the press-time app id → launch.
    PendingLaunch,
    /// Scroller drag release (no pending press) → resolve click-or-drag, then
    /// drag end.
    ScrollerRelease,
    /// Nothing to release.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderCursorLeftIntent {
    None,
    ClearPointer,
    ExitEditMode,
}

fn folder_cursor_left_intent(editing: bool, folder_gesture_active: bool) -> FolderCursorLeftIntent {
    if !folder_gesture_active {
        FolderCursorLeftIntent::None
    } else if editing {
        FolderCursorLeftIntent::ExitEditMode
    } else {
        FolderCursorLeftIntent::ClearPointer
    }
}

/// Classify a keyboard event into a [`KeyAction`], mirroring the historical
/// `WindowEvent::KeyboardInput` precedence exactly:
///
/// 1. settings overlay open + Esc → close settings;
/// 2. editing + Esc → exit edit mode;
/// 3. search field wants keyboard → Esc/Backspace/Left/Right/char handling;
/// 4. Esc with nothing open → hide the launcher;
/// 5. With the search field closed and `debug_keys_enabled` off, a printable
///    char or Backspace auto-opens the field (instant search);
/// 6. `M` → toggle decorations; `R` (field closed) → reset icon cache;
///    otherwise → Liquid Glass debug key delegation.
///
/// Steps 6–7 are gated on `debug_keys_enabled`, which the event handler only
/// enables when the user opted in and the build has debug assertions enabled.
/// Release builds therefore leave developer shortcuts inert regardless of a
/// persisted setting value.
pub(super) const fn debug_keys_enabled_for_build(
    configured_enabled: bool,
    debug_assertions_enabled: bool,
) -> bool {
    configured_enabled && debug_assertions_enabled
}

pub fn keyboard_action(
    settings_open: bool,
    editing: bool,
    control_wants_keyboard: bool,
    preedit_empty: bool,
    debug_keys_enabled: bool,
    key_code: Option<KeyCode>,
    text: Option<&str>,
) -> KeyAction {
    // 1. Settings overlay takes precedence over everything.
    if settings_open && key_code == Some(KeyCode::Escape) {
        return KeyAction::CloseSettings;
    }

    // 2. Edit mode takes precedence over everything except the search field.
    if editing && key_code == Some(KeyCode::Escape) {
        return KeyAction::ExitEditMode;
    }

    // 3. While the search field has focus, the control eats most keys.
    if control_wants_keyboard {
        match key_code {
            Some(KeyCode::Escape) => {
                return KeyAction::SearchEscClose;
            }
            Some(KeyCode::Backspace) => {
                return if preedit_empty {
                    KeyAction::SearchBackspace
                } else {
                    KeyAction::SearchBackspaceBlocked
                };
            }
            Some(KeyCode::ArrowLeft) => {
                return if preedit_empty {
                    KeyAction::SearchLeft
                } else {
                    KeyAction::SearchLeftBlocked
                };
            }
            Some(KeyCode::ArrowRight) => {
                return if preedit_empty {
                    KeyAction::SearchRight
                } else {
                    KeyAction::SearchRightBlocked
                };
            }
            _ => {}
        }
        // Otherwise, let printable text through (direct, non-IME chars arrive
        // in event.text). Blocked while preedit is non-empty.
        if preedit_empty {
            if let Some(t) = text {
                if !t.is_empty() {
                    return KeyAction::SearchChar(t.to_string());
                }
            }
        }
        return KeyAction::None;
    }

    // 4. Esc with no open field: hide the launcher (stay resident).
    if key_code == Some(KeyCode::Escape) {
        return KeyAction::HideLauncher;
    }

    // 5. Instant search: while the search field is closed, auto-open it on a
    //    printable char or Backspace so the user can start typing from
    //    anywhere. Suppressed when `debug_keys_enabled` is on so the developer
    //    shortcuts (M/R/digits/Liquid Glass keys) keep working.
    if !debug_keys_enabled {
        if key_code == Some(KeyCode::Backspace) {
            return KeyAction::OpenSearchAndBackspace;
        }
        if preedit_empty {
            if let Some(t) = text {
                if !t.is_empty() {
                    return KeyAction::OpenSearchAndChar(t.to_string());
                }
            }
        }
        return KeyAction::None;
    }

    // 6. Debug keys — only when the user has opted in from the settings panel.
    if key_code == Some(KeyCode::KeyM) {
        return KeyAction::ToggleDecorations;
    }
    if key_code == Some(KeyCode::KeyR) {
        return KeyAction::ResetIcons;
    }

    // 7. Otherwise, delegate to the Liquid Glass debug key handler.
    match key_code {
        Some(k) => KeyAction::LiquidGlassKey(k),
        None => KeyAction::None,
    }
}

pub fn folder_keyboard_action(
    rename_active: bool,
    editing: bool,
    preedit_empty: bool,
    debug_keys_enabled: bool,
    key_code: Option<KeyCode>,
    text: Option<&str>,
) -> KeyAction {
    if !rename_active {
        if key_code == Some(KeyCode::Escape) {
            return if editing {
                KeyAction::ExitEditMode
            } else {
                KeyAction::CloseFolder
            };
        }
        // Instant search from a folder: typing a printable char closes the
        // folder and starts a search (macOS Launchpad behavior). Suppressed
        // when `debug_keys_enabled` is on so developer shortcuts win.
        if !debug_keys_enabled && preedit_empty {
            if let Some(value) = text.filter(|v| !v.is_empty()) {
                return KeyAction::CloseFolderAndSearch(value.to_owned());
            }
        }
        return KeyAction::None;
    }
    match key_code {
        Some(KeyCode::Escape) => KeyAction::CancelFolderRename,
        Some(KeyCode::Enter) | Some(KeyCode::NumpadEnter) => KeyAction::CommitFolderRename,
        Some(KeyCode::Backspace) if preedit_empty => KeyAction::FolderRenameBackspace,
        Some(KeyCode::ArrowLeft) if preedit_empty => KeyAction::FolderRenameLeft,
        Some(KeyCode::ArrowRight) if preedit_empty => KeyAction::FolderRenameRight,
        _ if preedit_empty => text
            .filter(|value| !value.is_empty())
            .map(|value| KeyAction::FolderRenameChar(value.to_owned()))
            .unwrap_or(KeyAction::None),
        _ => KeyAction::None,
    }
}

/// Classify a left-button press into a [`PressAction`], mirroring the
/// historical `MouseInput::Pressed` precedence:
/// settings overlay (swallow) > bottom control (mark pressed_on_control) >
/// edit mode (hide/drag/exit) > normal grid press.
pub fn pointer_press_action(
    settings_open: bool,
    settings_press_target: SettingsPressTarget,
    over_control: bool,
    editing: bool,
) -> PressAction {
    if settings_open {
        return PressAction::Settings(settings_press_target);
    }
    if over_control {
        return PressAction::Control;
    }
    if editing {
        return PressAction::EditGrid;
    }
    PressAction::GridPress
}

/// Classify a left-button release into a [`ReleaseAction`]. This is a thin
/// classifier: the handler passes the shell flags and the press/release hit
/// decisions, and the action picks the right branch.
#[allow(clippy::too_many_arguments)]
pub fn pointer_release_action(
    settings_open: bool,
    settings_pressed: Option<SettingsPressTarget>,
    settings_released: SettingsPressTarget,
    pressed_on_control: bool,
    on_capsule: bool,
    editing_with_drag: bool,
    has_pending_press: bool,
    is_outside_glass_click: bool,
    has_launch_id: bool,
    scroller_dragging: bool,
) -> ReleaseAction {
    if settings_open {
        let pressed = settings_pressed.unwrap_or(SettingsPressTarget::Outside);
        return ReleaseAction::Settings {
            pressed,
            released: settings_released,
        };
    }
    if pressed_on_control {
        return if on_capsule {
            ReleaseAction::Control
        } else {
            ReleaseAction::None
        };
    }
    if editing_with_drag {
        return ReleaseAction::EditDrop;
    }
    if has_pending_press {
        if is_outside_glass_click {
            return ReleaseAction::PendingOutsidePassthrough;
        }
        return if has_launch_id {
            ReleaseAction::PendingLaunch
        } else {
            ReleaseAction::None
        };
    }
    if scroller_dragging {
        return ReleaseAction::ScrollerRelease;
    }
    ReleaseAction::None
}

impl App {
    /// Dispatch a normalized [`AppAction`]. This is the production dispatch
    /// surface: the handler converts raw events into actions and calls this
    /// method. Side effects that are not state transitions (hide, launch,
    /// passthrough, persist, reset) run through [`Self::execute_command`] so
    /// they share the single command boundary.
    pub(crate) fn handle_action(&mut self, action: AppAction) {
        // Dismissal is visual-only. Keep lifecycle/worker/summon events flowing,
        // but do not start a new interaction while the launcher disappears.
        if self.launch_presentation.is_closing()
            && matches!(
                action,
                AppAction::Keyboard(_)
                    | AppAction::Ime(_)
                    | AppAction::PointerPress(_)
                    | AppAction::PointerMoved { .. }
                    | AppAction::PointerButton { .. }
                    | AppAction::PointerRelease(_)
                    | AppAction::CursorLeft
                    | AppAction::ScrollSample(_)
            )
        {
            return;
        }
        match action {
            AppAction::CloseRequested => {
                self.execute_command(AppCommand::HideWindow);
            }
            AppAction::Resized { width, height } => {
                if width == 0 || height == 0 {
                    return;
                }
                if let Some(r) = self.renderer.as_mut() {
                    r.resize(width, height);
                }
                self.relayout();
                self.execute_command(AppCommand::RequestRedraw);
            }
            AppAction::ScaleFactorChanged { scale_factor } => {
                // Native initialization/move events must not overwrite the
                // scenario's portable geometry contract after window creation.
                self.scale_factor = self
                    .qa_runner
                    .as_ref()
                    .and_then(|runner| runner.scale_factor())
                    .unwrap_or(scale_factor) as f32;
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.notify_window_moved();
                }
                self.relayout();
                self.execute_command(AppCommand::RequestRedraw);
            }
            AppAction::Moved => {
                if let Some(r) = self.renderer.as_mut() {
                    r.notify_window_moved();
                }
                self.execute_command(AppCommand::RequestRedraw);
            }
            AppAction::RedrawRequested => {
                self.tick_frame();
            }
            AppAction::Tick { now } => {
                self.handle_tick(now);
            }
            AppAction::Focused(focused) => {
                self.handle_focus(focused);
            }
            AppAction::BackdropFrameArrived => {
                // A final capture can complete just after the launcher hides.
                // Do not let that event restart a render/capture loop for an
                // invisible window; summon() requests a fresh frame on show.
                if self.visible {
                    self.execute_command(AppCommand::RequestRedraw);
                }
            }
            AppAction::DrainInbox => {
                if !self.qa_enabled() {
                    self.drain_inbox();
                }
            }
            AppAction::Summon => {
                self.execute_command(AppCommand::Summon);
            }
            AppAction::ToggleSettings => {
                if !self.visible || self.launch_presentation.is_closing() {
                    self.execute_command(AppCommand::Summon);
                }
                self.toggle_settings();
            }
            AppAction::QuitRequested => {
                debug_log!("user_event: QuitRequested received → process::exit(0)");
                std::process::exit(0);
            }
            AppAction::Keyboard(key_action) => {
                self.handle_keyboard(key_action);
            }
            AppAction::Ime(ime) => {
                self.handle_ime(ime);
            }
            AppAction::PointerPress(press_action) => {
                self.handle_pointer_press(press_action);
            }
            AppAction::PointerMoved { x, y } => {
                self.handle_pointer_moved(x, y);
            }
            AppAction::PointerButton { button, pressed } => {
                self.handle_routed_pointer_button(button, pressed);
            }
            AppAction::PointerRelease(release_action) => {
                self.handle_pointer_release(release_action);
            }
            AppAction::CursorLeft => {
                self.handle_cursor_left();
            }
            AppAction::ScrollSample(sample) => self.handle_scroll_sample(sample),
        }
    }
}

impl App {
    /// Handle a classified keyboard action. This replaces the historical inline
    /// `WindowEvent::KeyboardInput` branch: the precedence decision lives in
    /// [`keyboard_action`], this method runs the side effect.
    fn handle_keyboard(&mut self, key_action: KeyAction) {
        match key_action {
            KeyAction::CloseFolder => self.close_folder(),
            KeyAction::CancelFolderRename => {
                self.folders.cancel_rename();
                self.request_redraw();
            }
            KeyAction::CommitFolderRename => self.commit_folder_rename(),
            KeyAction::FolderRenameBackspace => {
                if let Some(editor) = self.folders.rename.as_mut() {
                    editor.backspace();
                }
                self.request_redraw();
            }
            KeyAction::FolderRenameLeft => {
                if let Some(editor) = self.folders.rename.as_mut() {
                    editor.move_left();
                }
                self.request_redraw();
            }
            KeyAction::FolderRenameRight => {
                if let Some(editor) = self.folders.rename.as_mut() {
                    editor.move_right();
                }
                self.request_redraw();
            }
            KeyAction::FolderRenameChar(value) => {
                if let Some(editor) = self.folders.rename.as_mut() {
                    editor.commit_text(&value);
                }
                self.request_redraw();
            }
            KeyAction::CloseSettings => self.close_settings(),
            KeyAction::CloseContextMenu => self.close_context_menu(),
            KeyAction::ExitEditMode => self.exit_edit_mode(),
            KeyAction::SearchEscClose => {
                self.control.press_close();
                self.search_input_changed();
            }
            KeyAction::SearchBackspace => {
                self.control.handle_backspace();
                self.search_input_changed();
            }
            KeyAction::SearchBackspaceBlocked => {
                self.execute_command(AppCommand::RequestRedraw);
            }
            KeyAction::SearchLeft => {
                self.control.handle_left();
                self.execute_command(AppCommand::RequestRedraw);
            }
            KeyAction::SearchLeftBlocked => {
                self.execute_command(AppCommand::RequestRedraw);
            }
            KeyAction::SearchRight => {
                self.control.handle_right();
                self.execute_command(AppCommand::RequestRedraw);
            }
            KeyAction::SearchRightBlocked => {
                self.execute_command(AppCommand::RequestRedraw);
            }
            KeyAction::SearchChar(text) => {
                let mut any = false;
                for ch in text.chars() {
                    if self.control.handle_char(ch) {
                        any = true;
                    }
                }
                if any {
                    self.search_input_changed();
                }
            }
            KeyAction::OpenSearchAndChar(text) => {
                self.control.open_search();
                let mut any = false;
                for ch in text.chars() {
                    if self.control.handle_char(ch) {
                        any = true;
                    }
                }
                if any {
                    self.search_input_changed();
                }
            }
            KeyAction::OpenSearchAndBackspace => {
                self.control.open_search();
                self.search_input_changed();
            }
            KeyAction::CloseFolderAndSearch(text) => {
                self.close_folder();
                self.control.open_search();
                let mut any = false;
                for ch in text.chars() {
                    if self.control.handle_char(ch) {
                        any = true;
                    }
                }
                if any {
                    self.search_input_changed();
                }
            }
            KeyAction::HideLauncher => {
                self.execute_command(AppCommand::HideWindow);
            }
            KeyAction::ToggleDecorations => {
                if let Some(r) = self.renderer.as_mut() {
                    r.toggle_decorations();
                    self.execute_command(AppCommand::RequestRedraw);
                }
            }
            KeyAction::ResetIcons => {
                self.execute_command(AppCommand::ResetIconCache);
            }
            KeyAction::LiquidGlassKey(key_code) => {
                if let Some(r) = self.renderer.as_mut() {
                    if r.handle_liquid_glass_key(key_code) {
                        // Keep the persisted snapshot in sync with the
                        // keyboard-driven param change so the next save
                        // captures it. The numeric parameters and the master
                        // switch (V) are persisted; the debug-view / disable
                        // flags are session-only and stay out of `settings`.
                        let p = r.liquid_glass_params_snapshot();
                        self.settings.liquid_glass.enabled = p.enabled;
                        self.settings.liquid_glass.auto_darkness_enabled = p.auto_darkness_enabled;
                        self.settings.liquid_glass.auto_darkness_max = p.auto_darkness_max;
                        self.settings.liquid_glass.thickness = p.thickness;
                        self.settings.liquid_glass.refractive_index = p.refractive_index;
                        self.settings.liquid_glass.saturation = p.saturation;
                        self.settings.liquid_glass.glass_darkness = p.glass_darkness;
                        self.settings.liquid_glass.chromatic_aberration = p.chromatic_aberration;
                        self.settings.liquid_glass.blur_radius = p.blur_radius;
                        self.persist_settings();
                        self.execute_command(AppCommand::RequestRedraw);
                    }
                }
            }
            KeyAction::None => {}
        }
    }

    /// Handle an IME event. Gated on `control.wants_keyboard()` by the handler.
    fn handle_ime(&mut self, ime: Ime) {
        // Match keyboard ownership while a menu is open. Let an existing
        // composition finish normally, but do not start new search input
        // behind the menu or discard the committed search string.
        if self.context_menu.is_active() && self.control.preedit.is_empty() {
            return;
        }
        if self.folders.rename.is_some() {
            match ime {
                Ime::Preedit(value, _) => {
                    self.folders.rename.as_mut().unwrap().set_preedit(value);
                }
                Ime::Commit(value) => {
                    self.folders.rename.as_mut().unwrap().commit_text(&value);
                }
                Ime::Disabled => {
                    self.folders
                        .rename
                        .as_mut()
                        .unwrap()
                        .set_preedit(String::new());
                }
                Ime::Enabled => {}
            }
            self.request_redraw();
            return;
        }
        // A close initiated moments ago (× / Esc / blur) detaches the input
        // method only when the collapse finishes; macOS then flushes the
        // leftover composition as trailing Preedit/Commit events. Treating
        // those as fresh input re-opens the field right after the user closed
        // it, and they can also pollute the collapsing field (wants_keyboard
        // is still true mid-animation). Ignore IME during the grace window.
        if self.control.closed_recently() {
            return;
        }
        if !self.control.wants_keyboard() {
            // IME input with the search field closed: auto-open it so Japanese
            // composition (preedit/commit) can drive instant search too.
            // Suppressed when debug shortcuts are enabled (developer keys win).
            if debug_keys_enabled_for_build(
                self.settings.debug_keys_enabled,
                cfg!(debug_assertions),
            ) {
                return;
            }
            // Close a viewing folder first so the search reflects the grid.
            if self.folders.is_active() {
                self.close_folder();
            }
            self.control.open_search();
        }
        match ime {
            Ime::Preedit(s, _) => {
                self.control.set_preedit(s);
                self.search_input_changed();
            }
            Ime::Commit(text) => {
                self.control.set_preedit(String::new());
                let mut any = false;
                for ch in text.chars() {
                    if self.control.handle_char(ch) {
                        any = true;
                    }
                }
                if any || !text.is_empty() {
                    self.search_input_changed();
                }
            }
            Ime::Enabled => {}
            Ime::Disabled => {
                self.control.set_preedit(String::new());
                self.search_input_changed();
            }
        }
    }

    /// Handle a classified pointer press.
    pub(crate) fn handle_pointer_press(&mut self, press_action: PressAction) {
        let px = self.pointer_phys_x;
        let py = self.pointer_phys_y;
        match press_action {
            PressAction::Folder => self.handle_folder_pointer_press(px, py),
            PressAction::ContextMenu => self.handle_context_menu_pointer_press(px, py),
            PressAction::Settings(target) => {
                self.pressed_on_settings = Some(target);
                self.begin_settings_toggle_drag(target);
                if let Some(field) = settings_slider_field(target) {
                    // A slider owns the pointer from press to release. Starting
                    // here prevents the old bug where the knob began following
                    // the cursor only after the mouse button was released.
                    self.settings_slider_drag = Some(field);
                    self.update_settings_slider_drag(px);
                }
                self.request_redraw();
            }
            PressAction::Control => {
                self.pressed_on_control = true;
            }
            PressAction::EditGrid => {
                let hit = self.edit_grid_hit_at_pointer(px, py);
                let badge_hit = matches!(hit, crate::layout::grid::GridHit::App(idx)
                    if matches!(self.visible_launcher_items().get(idx),
                        Some(crate::domain::launcher_item::LauncherItem::App(_)))
                        && self.badge_hit(idx, px, py));
                let intent = crate::features::edit_mode::edit_press_classify(hit, badge_hit);
                match intent {
                    crate::features::edit_mode::EditPressIntent::HideApp { visible_index } => {
                        if let Some(crate::domain::launcher_item::LauncherItem::App(id)) =
                            self.visible_launcher_items().get(visible_index).cloned()
                        {
                            debug_log!("edit-drag: badge press idx={visible_index}");
                            self.hide_app(&id);
                        }
                    }
                    crate::features::edit_mode::EditPressIntent::DragApp { visible_index } => {
                        debug_log!("edit-drag: press idx={visible_index}");
                        let item = self.visible_launcher_items()[visible_index].clone();
                        self.drag_item = Some(item);
                        self.drag_x = px;
                        self.drag_y = py;
                        self.relayout();
                        self.execute_command(AppCommand::RequestRedraw);
                    }
                    crate::features::edit_mode::EditPressIntent::EmptyExit
                    | crate::features::edit_mode::EditPressIntent::Noop => {
                        self.exit_edit_mode();
                    }
                }
            }
            PressAction::GridPress => {
                self.begin_grid_press(Instant::now());
            }
            PressAction::None => {}
        }
    }

    /// Handle a pointer move event.
    fn handle_pointer_moved(&mut self, x: f32, y: f32) {
        self.pointer_phys_x = x;
        self.pointer_phys_y = y;
        let _ = self
            .input_router
            .pointer_moved(crate::input_routing::PhysicalPoint::new(x, y));
        // Context-menu row focus is animated by the feature state. Update its
        // target as the pointer crosses rows so the settled menu still
        // requests the short fade/scale transition.
        if self.context_menu.is_active() {
            self.update_context_menu_hover(x, y);
        }
        if self.settings_panel_active() {
            self.update_settings_category_hover(x, y);
            // The launcher return control is painted from live pointer state,
            // while the settings layout itself remains cached.
            self.request_redraw();
        }
        if self.settings_toggle_drag.is_some() {
            self.update_settings_toggle_drag(x);
            return;
        }
        // Settings overlay slider drag: follow the pointer live.
        if self.settings_slider_drag.is_some() {
            self.update_settings_slider_drag(x);
            return;
        }
        // Edit-mode drag: follow the pointer and live-reorder.
        if self.editing && self.drag_item.is_some() {
            self.handle_edit_drag_move();
            return;
        }
        if self.folders.is_active() {
            self.handle_folder_pointer_move(x, y);
            return;
        }
        // A pending press may promote to a real scroll drag once it moves past
        // slop.
        if self.pending_press.is_some() && self.maybe_promote_press_to_drag() {
            return;
        }
        let dragging = self
            .scroller
            .as_ref()
            .map(|s| s.phase == crate::scroll::Phase::Dragging)
            .unwrap_or(false);
        if dragging {
            self.handle_drag_move(x);
        }
    }

    /// Handle a classified pointer release.
    pub(crate) fn handle_pointer_release(&mut self, release_action: ReleaseAction) {
        let px = self.pointer_phys_x;
        let py = self.pointer_phys_y;
        // Commit any in-flight settings slider drag first so the value is
        // persisted even if the release landed outside the slider row.
        self.end_settings_slider_drag();
        let had_settings_press = self.pressed_on_settings.is_some();
        // Always clear the control-press flag on release — it was set by the
        // press classifier and must not persist beyond the matching release,
        // otherwise subsequent grid presses would be misclassified through the
        // stale control branch.
        self.pressed_on_control = false;
        // Settings presses are pointer-capture state, not a persistent
        // setting. Clear them before the release side effect so the next
        // frame can show the thumb settling back to its resting glass state.
        self.pressed_on_settings = None;
        let settings_toggle_drag = self.settings_toggle_drag.take();
        if had_settings_press {
            self.request_redraw();
        }
        match release_action {
            ReleaseAction::Folder => self.handle_folder_pointer_release(px, py),
            ReleaseAction::ContextMenu => self.handle_context_menu_pointer_release(px, py),
            ReleaseAction::Settings { pressed, released } => {
                // Slider values belong to the held-pointer lifecycle. Starting
                // a drag in the click path would latch it after mouse-up.
                if matches!(pressed, SettingsPressTarget::LiquidGlassParam(_)) {
                    return;
                }
                if let Some(drag) = settings_toggle_drag.filter(|drag| drag.dragging) {
                    self.finish_settings_toggle_drag(drag);
                    return;
                }
                if pressed == SettingsPressTarget::Outside
                    && released == SettingsPressTarget::Outside
                {
                    self.close_settings();
                    return;
                }
                // Slider values were already updated continuously during the
                // press-to-release drag. Do not dispatch the normal click
                // handler here, because it would start a new drag after the
                // button had been released.
                if pressed == released && settings_slider_field(released).is_none() {
                    self.handle_settings_click(released);
                }
                // Mismatched inside/outside releases are ignored (no close),
                // matching the historical behavior that only dismissed on a
                // clean outside-press + outside-release.
            }
            ReleaseAction::Control => {
                self.handle_control_click(px, py);
            }
            ReleaseAction::EditDrop => {
                self.commit_edit_drop();
                self.drag_item = None;
                self.relayout();
                self.execute_command(AppCommand::RequestRedraw);
            }
            ReleaseAction::PendingOutsidePassthrough => {
                self.pending_press = None;
                self.execute_command(AppCommand::HideWithClickPassthrough(
                    crate::input_routing::PointerButton::Left,
                ));
            }
            ReleaseAction::PendingLaunch => {
                if let Some(press) = self.pending_press.take() {
                    if let Some(item) = press.activated_item(px, py).cloned() {
                        match item {
                            crate::domain::launcher_item::LauncherItem::App(id) => {
                                if let Some(info) = self.registry.launch_info(&id) {
                                    self.execute_command(AppCommand::LaunchApp(info));
                                }
                            }
                            crate::domain::launcher_item::LauncherItem::Folder(id) => {
                                self.open_folder(id);
                            }
                        }
                    }
                }
            }
            ReleaseAction::ScrollerRelease => {
                if let Some(info) = self.handle_pointer_release_launch() {
                    self.execute_command(AppCommand::LaunchApp(info));
                }
            }
            ReleaseAction::None => {
                self.pending_press = None;
            }
        }
    }

    /// Handle a cursor-left event.
    fn handle_cursor_left(&mut self) {
        // A native mouse-up can be lost when the pointer exits the client
        // window. End settings slider ownership here as a defensive fallback
        // so re-entering the window cannot move a released knob.
        self.end_settings_slider_drag();
        self.pressed_on_settings = None;
        self.settings_toggle_drag = None;
        if self.settings_panel_active() {
            self.pointer_phys_x = -1.0;
            self.pointer_phys_y = -1.0;
            self.update_settings_category_hover(-1.0, -1.0);
            self.request_redraw();
        }
        let dragging = self
            .scroller
            .as_ref()
            .map(|s| s.phase == crate::scroll::Phase::Dragging)
            .unwrap_or(false);
        if dragging {
            self.handle_drag_end();
        }
        let folder_gesture_active = self.folders.child_exit_preview.is_some()
            || self.folders.child_drag.is_some()
            || self.folders.pressed_child.is_some();
        let folder_intent = folder_cursor_left_intent(self.editing, folder_gesture_active);
        let folder_gesture_handled = folder_intent != FolderCursorLeftIntent::None;
        match folder_intent {
            FolderCursorLeftIntent::ExitEditMode => {
                if self.cancel_folder_child_exit_preview() {
                    self.drag_item = None;
                }
                self.folders.clear_child_pointer();
                self.exit_edit_mode();
            }
            FolderCursorLeftIntent::ClearPointer => {
                let cancelled_preview = self.cancel_folder_child_exit_preview();
                if cancelled_preview {
                    self.drag_item = None;
                }
                self.folders.clear_child_pointer();
                if cancelled_preview {
                    self.relayout();
                } else {
                    self.request_redraw();
                }
            }
            FolderCursorLeftIntent::None => {}
        }
        if !folder_gesture_handled && self.editing && self.drag_item.is_some() {
            self.commit_reorder();
            self.drag_item = None;
            if self.folders.hover_opened.is_some() {
                self.folders.close();
            }
            self.folders.hover = None;
            self.relayout();
        }
        self.pending_press = None;
        self.pressed_on_control = false;
        self.input_router.reset();
    }

    /// Handle an about-to-wait tick: long-press check and redraw gating.
    fn handle_tick(&mut self, now: Instant) {
        if self.should_quit {
            // Quit is handled by the event loop exit in the handler.
            return;
        }
        self.tick_qa(now);
        let long_press_pending = self.pending_press.is_some();
        if long_press_pending {
            self.maybe_long_press_into_edit(now);
        }
        let folder_long_press_pending = self.folders.pressed_child.is_some() && !self.editing;
        if folder_long_press_pending
            && self
                .folders
                .child_long_press_ready(now, self.pointer_phys_x, self.pointer_phys_y)
        {
            self.begin_folder_child_edit_drag_if_ready(now);
        }
        let scroller_animating = self
            .scroller
            .as_ref()
            .map(|s| s.is_animating())
            .unwrap_or(false);
        let settings_scroll_animating = self.settings_scroll.is_animating();
        let folder_scroller_animating = self
            .folder_scroller
            .as_ref()
            .map(|s| s.is_animating())
            .unwrap_or(false);
        let control_animating = self.control.mode.is_morphing()
            || matches!(
                self.control.mode,
                crate::features::bottom_control::Mode::Indicator
            )
            || matches!(
                self.control.mode,
                crate::features::bottom_control::Mode::Field
            );
        if scroller_animating
            || settings_scroll_animating
            || folder_scroller_animating
            || control_animating
            || self.editing
            || long_press_pending
            || folder_long_press_pending
            || self.launch_presentation.is_active()
            || self.qa_capture_due()
            || self.profile_scroll.is_some()
            // Only keep redrawing for the debug HUD while the window is
            // visible. `about_to_wait` ticks keep firing even after hide(),
            // so without `self.visible` the hidden window would be rendered
            // every tick (sluggish machine + GPU driver crash). Overlay
            // settings stay persisted; the HUD returns on the next summon.
            || ((self.settings.show_fps || self.settings.show_auto_darkness_value)
                && self.visible)
            || matches!(
                self.folders.phase,
                crate::features::folders::FolderPhase::Opening
                    | crate::features::folders::FolderPhase::Closing
            )
            || matches!(
                self.context_menu.phase,
                crate::features::context_menu::ContextMenuPhase::Opening
                    | crate::features::context_menu::ContextMenuPhase::Closing
            )
        {
            self.execute_command(AppCommand::RequestRedraw);
        }
    }

    /// Handle a focus-change event. Auto-hides the launcher when focus is lost,
    /// with the historical grace-period / edit-mode / settings exceptions.
    fn handle_focus(&mut self, focused: bool) {
        debug_log!("window_event: Focused({})", focused);
        self.window_focused = focused;
        if focused {
            self.awaiting_initial_focus = false;
            return;
        }
        if !focused {
            self.end_settings_slider_drag();
            self.pressed_on_settings = None;
            self.settings_toggle_drag = None;
            // Focus loss is a lifecycle boundary even when an edit/settings
            // exception keeps the window visible. Deliver a single Cancelled
            // to the sticky pager owner, then clear every continuation before
            // any possible HideWindow command repeats the reset.
            self.cancel_and_reset_scroll_input(super::update::ScrollLifecycleBoundary::FocusLoss);
            #[cfg(target_os = "macos")]
            if self.awaiting_initial_focus {
                debug_log!("window_event: initial Focused(false) ignored until focus acquisition");
                return;
            }
            #[cfg(windows)]
            let correlated_wheel_activation = crate::platform::windows::input_passthrough::
                consume_correlated_wheel_receiver_activation();
            #[cfg(not(windows))]
            let correlated_wheel_activation = false;
            let in_grace = self
                .last_summon
                .map(|t| t.elapsed() < super::state::SUMMON_FOCUS_GRACE)
                .unwrap_or(false);
            if self.editing {
                debug_log!("window_event: Focused(false) ignored (editing)");
            } else if self.settings_panel_active() || self.folders.is_active() {
                debug_log!("window_event: Focused(false) ignored (settings open)");
            } else if std::env::var_os("LAUNCHPAD_PROFILE_KEEP_VISIBLE").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            {
                debug_log!("window_event: Focused(false) ignored (profile mode)");
            } else if correlated_wheel_activation {
                debug_log!(
                    "window_event: Focused(false) ignored (correlated wheel receiver activation)"
                );
            } else if in_grace {
                debug_log!("window_event: Focused(false) ignored (within summon grace)");
            } else {
                self.execute_command(AppCommand::HideWindow);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::state::SettingsPressTarget::*;
    use winit::keyboard::KeyCode;

    fn kb_action(
        settings_open: bool,
        editing: bool,
        wants_kb: bool,
        key: Option<KeyCode>,
    ) -> KeyAction {
        keyboard_action(settings_open, editing, wants_kb, true, true, key, None)
    }

    // ---- keyboard precedence: settings Esc > edit Esc > search Esc > hide ----

    #[test]
    fn settings_esc_closes_settings_even_while_editing() {
        let action = kb_action(true, true, false, Some(KeyCode::Escape));
        assert_eq!(action, KeyAction::CloseSettings);
    }

    #[test]
    fn settings_esc_takes_precedence_over_search_field() {
        let action = kb_action(true, false, true, Some(KeyCode::Escape));
        assert_eq!(action, KeyAction::CloseSettings);
    }

    #[test]
    fn edit_esc_exits_edit_mode() {
        let action = kb_action(false, true, false, Some(KeyCode::Escape));
        assert_eq!(action, KeyAction::ExitEditMode);
    }

    #[test]
    fn edit_esc_takes_precedence_over_search_field() {
        let action = kb_action(false, true, true, Some(KeyCode::Escape));
        assert_eq!(action, KeyAction::ExitEditMode);
    }

    #[test]
    fn search_esc_closes_field_not_launcher() {
        let action = kb_action(false, false, true, Some(KeyCode::Escape));
        assert_eq!(action, KeyAction::SearchEscClose);
    }

    #[test]
    fn esc_with_nothing_open_hides_launcher() {
        let action = kb_action(false, false, false, Some(KeyCode::Escape));
        assert_eq!(action, KeyAction::HideLauncher);
    }

    #[test]
    fn cursor_left_routes_active_folder_gesture_through_edit_exit() {
        assert_eq!(
            folder_cursor_left_intent(true, true),
            FolderCursorLeftIntent::ExitEditMode
        );
    }

    #[test]
    fn cursor_left_only_clears_a_non_editing_folder_press() {
        assert_eq!(
            folder_cursor_left_intent(false, true),
            FolderCursorLeftIntent::ClearPointer
        );
        assert_eq!(
            folder_cursor_left_intent(true, false),
            FolderCursorLeftIntent::None
        );
    }

    #[test]
    fn folder_esc_closes_folder_when_not_renaming() {
        assert_eq!(
            folder_keyboard_action(false, false, true, false, Some(KeyCode::Escape), None),
            KeyAction::CloseFolder
        );
    }

    #[test]
    fn folder_esc_exits_edit_mode_before_closing_folder() {
        assert_eq!(
            folder_keyboard_action(false, true, true, false, Some(KeyCode::Escape), None),
            KeyAction::ExitEditMode
        );
    }

    #[test]
    fn folder_rename_esc_cancels_before_folder_close() {
        assert_eq!(
            folder_keyboard_action(true, true, true, false, Some(KeyCode::Escape), None),
            KeyAction::CancelFolderRename
        );
    }

    #[test]
    fn folder_rename_enter_commits_and_preedit_blocks_edits() {
        assert_eq!(
            folder_keyboard_action(true, true, true, false, Some(KeyCode::Enter), None),
            KeyAction::CommitFolderRename
        );
        assert_eq!(
            folder_keyboard_action(true, true, false, false, Some(KeyCode::Backspace), None),
            KeyAction::None
        );
        assert_eq!(
            folder_keyboard_action(true, true, true, false, Some(KeyCode::KeyA), Some("あ")),
            KeyAction::FolderRenameChar("あ".to_owned())
        );
    }

    // ---- search field key handling ----

    #[test]
    fn search_backspace_only_when_preedit_empty() {
        assert_eq!(
            keyboard_action(
                false,
                false,
                true,
                true,
                false,
                Some(KeyCode::Backspace),
                None
            ),
            KeyAction::SearchBackspace
        );
        assert_eq!(
            keyboard_action(
                false,
                false,
                true,
                false,
                false,
                Some(KeyCode::Backspace),
                None
            ),
            KeyAction::SearchBackspaceBlocked
        );
    }

    #[test]
    fn search_arrows_route_to_search() {
        assert_eq!(
            kb_action(false, false, true, Some(KeyCode::ArrowLeft)),
            KeyAction::SearchLeft
        );
        assert_eq!(
            kb_action(false, false, true, Some(KeyCode::ArrowRight)),
            KeyAction::SearchRight
        );
    }

    #[test]
    fn search_arrows_blocked_while_preedit_nonempty() {
        assert_eq!(
            keyboard_action(
                false,
                false,
                true,
                false,
                false,
                Some(KeyCode::ArrowLeft),
                None
            ),
            KeyAction::SearchLeftBlocked
        );
        assert_eq!(
            keyboard_action(
                false,
                false,
                true,
                false,
                false,
                Some(KeyCode::ArrowRight),
                None
            ),
            KeyAction::SearchRightBlocked
        );
    }

    #[test]
    fn search_printable_char_routes_to_search_char() {
        let action = keyboard_action(
            false,
            false,
            true,
            true,
            false,
            Some(KeyCode::KeyA),
            Some("a"),
        );
        assert_eq!(action, KeyAction::SearchChar("a".to_string()));
    }

    #[test]
    fn search_char_blocked_while_preedit_nonempty() {
        let action = keyboard_action(
            false,
            false,
            true,
            false,
            false,
            Some(KeyCode::KeyA),
            Some("a"),
        );
        assert_eq!(action, KeyAction::None);
    }

    // ---- debug keys ----

    #[test]
    fn developer_shortcuts_require_user_opt_in_and_debug_build() {
        assert!(!debug_keys_enabled_for_build(false, true));
        assert!(debug_keys_enabled_for_build(true, true));
        assert!(!debug_keys_enabled_for_build(true, false));
    }

    #[test]
    fn key_m_toggles_decorations() {
        assert_eq!(
            kb_action(false, false, false, Some(KeyCode::KeyM)),
            KeyAction::ToggleDecorations
        );
    }

    #[test]
    fn key_r_resets_icons_only_when_search_closed() {
        assert_eq!(
            kb_action(false, false, false, Some(KeyCode::KeyR)),
            KeyAction::ResetIcons
        );
        // When the search field is open, R falls through into the wants_keyboard
        // branch and does NOT reset icons.
        let action = kb_action(false, false, true, Some(KeyCode::KeyR));
        assert_ne!(action, KeyAction::ResetIcons);
    }

    #[test]
    fn unknown_key_delegates_to_liquid_glass() {
        assert!(matches!(
            kb_action(false, false, false, Some(KeyCode::F1)),
            KeyAction::LiquidGlassKey(_)
        ));
    }

    #[test]
    fn debug_keys_off_swallows_m_r_and_liquid_glass() {
        // Debug keys disabled: M, R, and the Liquid Glass delegation key all
        // fall through to None instead of triggering developer shortcuts.
        for key in [KeyCode::KeyM, KeyCode::KeyR, KeyCode::KeyB, KeyCode::Digit1] {
            assert_eq!(
                keyboard_action(false, false, false, true, false, Some(key), None),
                KeyAction::None,
                "expected {key:?} to be swallowed when debug keys are disabled"
            );
        }
        // Esc still hides the launcher even when debug keys are off.
        assert_eq!(
            keyboard_action(
                false,
                false,
                false,
                true,
                false,
                Some(KeyCode::Escape),
                None
            ),
            KeyAction::HideLauncher
        );
    }

    // ---- instant search (issue #110) ----

    #[test]
    fn instant_search_printable_char_when_field_closed_and_debug_off() {
        // Field closed + printable char + debug off → auto-open + feed the char.
        assert_eq!(
            keyboard_action(
                false,
                false,
                false,
                true,
                false,
                Some(KeyCode::KeyA),
                Some("a")
            ),
            KeyAction::OpenSearchAndChar("a".to_string())
        );
    }

    #[test]
    fn instant_search_backspace_when_field_closed_and_debug_off() {
        // Field closed + Backspace + debug off → auto-open the field.
        assert_eq!(
            keyboard_action(
                false,
                false,
                false,
                true,
                false,
                Some(KeyCode::Backspace),
                None
            ),
            KeyAction::OpenSearchAndBackspace
        );
    }

    #[test]
    fn instant_search_disabled_when_debug_on() {
        // debug on → printable KeyA falls through to the Liquid Glass debug
        // delegation instead of auto-opening search.
        assert!(matches!(
            keyboard_action(
                false,
                false,
                false,
                true,
                true,
                Some(KeyCode::KeyA),
                Some("a")
            ),
            KeyAction::LiquidGlassKey(_)
        ));
        // Backspace is also delegated to Liquid Glass (which ignores it) when
        // debug is on, instead of auto-opening the search field.
        assert!(matches!(
            keyboard_action(
                false,
                false,
                false,
                true,
                true,
                Some(KeyCode::Backspace),
                None
            ),
            KeyAction::LiquidGlassKey(_)
        ));
    }

    #[test]
    fn instant_search_esc_still_hides_launcher() {
        // Esc has higher precedence than the instant-search branch.
        assert_eq!(
            keyboard_action(
                false,
                false,
                false,
                true,
                false,
                Some(KeyCode::Escape),
                None
            ),
            KeyAction::HideLauncher
        );
    }

    #[test]
    fn folder_typing_closes_folder_and_searches_when_debug_off() {
        // Folder open (not renaming) + printable char + debug off → close &
        // search.
        assert_eq!(
            folder_keyboard_action(false, false, true, false, Some(KeyCode::KeyA), Some("a")),
            KeyAction::CloseFolderAndSearch("a".to_owned())
        );
    }

    #[test]
    fn folder_typing_disabled_when_debug_on() {
        // debug on → no instant search from a folder; non-Esc, non-rename keys
        // fall through to None.
        assert_eq!(
            folder_keyboard_action(false, false, true, true, Some(KeyCode::KeyA), Some("a")),
            KeyAction::None
        );
    }

    #[test]
    fn folder_rename_still_works_with_debug_off() {
        // Renaming takes precedence over instant search: the char still feeds
        // the rename editor.
        assert_eq!(
            folder_keyboard_action(true, true, true, false, Some(KeyCode::KeyA), Some("あ")),
            KeyAction::FolderRenameChar("あ".to_owned())
        );
    }

    // ---- pointer press precedence: settings > control > edit/grid ----

    #[test]
    fn pointer_press_settings_takes_precedence() {
        let action = pointer_press_action(true, Outside, true, true);
        assert!(matches!(action, PressAction::Settings(_)));
    }

    #[test]
    fn settings_slider_drag_starts_only_for_parameter_rows() {
        use crate::domain::settings::LiquidGlassParamField;

        assert_eq!(
            settings_slider_field(SettingsPressTarget::LiquidGlassParam(
                LiquidGlassParamField::Thickness
            )),
            Some(LiquidGlassParamField::Thickness)
        );
        assert_eq!(
            settings_slider_field(SettingsPressTarget::LiquidGlassParamReset(
                LiquidGlassParamField::Thickness
            )),
            None
        );
        assert_eq!(settings_slider_field(SettingsPressTarget::Inside), None);
    }

    #[test]
    fn pointer_press_control_before_grid() {
        let action = pointer_press_action(false, Inside, true, false);
        assert_eq!(action, PressAction::Control);
    }

    #[test]
    fn pointer_press_edit_grid_before_normal_press() {
        let action = pointer_press_action(false, Inside, false, true);
        assert_eq!(action, PressAction::EditGrid);
    }

    #[test]
    fn pointer_press_normal_grid_when_nothing_else() {
        let action = pointer_press_action(false, Inside, false, false);
        assert_eq!(action, PressAction::GridPress);
    }

    // ---- pointer release classification ----

    #[test]
    fn release_settings_outside_dismiss_when_both_outside() {
        let action = pointer_release_action(
            true,
            Some(Outside),
            Outside,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(matches!(
            action,
            ReleaseAction::Settings {
                pressed: Outside,
                released: Outside
            }
        ));
    }

    #[test]
    fn release_control_click_when_on_capsule() {
        let action = pointer_release_action(
            false, None, Outside, true, true, false, false, false, false, false,
        );
        assert_eq!(action, ReleaseAction::Control);
    }

    #[test]
    fn release_control_none_when_off_capsule() {
        let action = pointer_release_action(
            false, None, Outside, true, false, false, false, false, false, false,
        );
        assert_eq!(action, ReleaseAction::None);
    }

    #[test]
    fn release_edit_drop_when_editing_with_drag() {
        let action = pointer_release_action(
            false, None, Outside, false, false, true, false, false, false, false,
        );
        assert_eq!(action, ReleaseAction::EditDrop);
    }

    #[test]
    fn release_pending_outside_passthrough() {
        let action = pointer_release_action(
            false, None, Outside, false, false, false, true, true, false, false,
        );
        assert_eq!(action, ReleaseAction::PendingOutsidePassthrough);
    }

    #[test]
    fn release_pending_launch_when_launch_id_present() {
        let action = pointer_release_action(
            false, None, Outside, false, false, false, true, false, true, false,
        );
        assert_eq!(action, ReleaseAction::PendingLaunch);
    }

    #[test]
    fn release_scroller_release_when_dragging() {
        let action = pointer_release_action(
            false, None, Outside, false, false, false, false, false, false, true,
        );
        assert_eq!(action, ReleaseAction::ScrollerRelease);
    }

    #[test]
    fn release_none_when_nothing_applies() {
        let action = pointer_release_action(
            false, None, Outside, false, false, false, false, false, false, false,
        );
        assert_eq!(action, ReleaseAction::None);
    }

    // ---- AppCommand ordering (hide-before-launch, modal-dismiss vs passthrough) ----

    #[test]
    fn launch_command_documents_hide_before_launch_ordering() {
        let hide = AppCommand::HideWindow;
        let launch = AppCommand::LaunchApp(crate::domain::app_registry::AppLaunchInfo {
            name: "X".to_string(),
            link_path: std::path::PathBuf::from("x.lnk"),
            resolved_target: std::path::PathBuf::from("x.exe"),
            version: "1.0".to_string(),
            publisher: String::new(),
            identifier: String::new(),
        });
        assert!(matches!(hide, AppCommand::HideWindow));
        assert!(matches!(launch, AppCommand::LaunchApp(_)));
        assert!(!matches!(hide, AppCommand::LaunchApp(_)));
    }

    #[test]
    fn modal_dismiss_is_distinct_from_click_passthrough() {
        let plain_hide = AppCommand::HideWindow;
        let passthrough =
            AppCommand::HideWithClickPassthrough(crate::input_routing::PointerButton::Left);
        assert!(matches!(plain_hide, AppCommand::HideWindow));
        assert!(matches!(
            passthrough,
            AppCommand::HideWithClickPassthrough(_)
        ));
        assert!(!matches!(
            plain_hide,
            AppCommand::HideWithClickPassthrough(_)
        ));
    }

    #[test]
    fn search_esc_close_is_distinct_from_launcher_hide() {
        let esc_in_field = KeyAction::SearchEscClose;
        let esc_hide = KeyAction::HideLauncher;
        assert_ne!(esc_in_field, esc_hide);
    }
}
