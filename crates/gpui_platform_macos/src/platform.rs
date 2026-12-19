use crate::{
    AppleActivity, AppleDispatcher, BoolExt, MacDisplay, MacKeyboardMapper, MacWindow, NSStringExt,
    events::key_to_menu_equivalent, main_thread_marker, ns_string, pasteboard::Pasteboard,
    renderer, set_active_window_cursor_style, system_notifications::NotificationCommand,
};
use anyhow::{Context as _, anyhow};
use block2::RcBlock;
use core_foundation::{runloop::CFRunLoopRun, string::CFStringRef};
use ctor::ctor;
use dispatch2::DispatchQueue;
use futures::{FutureExt, channel::oneshot};
use gpui::{
    Action, ActivationPolicy, ActivityGuard, AnyWindowHandle, BackgroundExecutor, ClipboardItem,
    CursorStyle, ForegroundExecutor, GraphicalEnvironment, KeyBindingContextPredicate, Keymap,
    Menu, MenuItem, OsAction, OsMenu, OwnedMenu, PathPromptOptions, Platform, PlatformDisplay,
    PlatformKeyboardLayout, PlatformKeyboardMapper, PlatformTextSystem, PlatformWindow, PowerMode,
    Result, SystemMenuType, Task, ThermalState, WindowAppearance, WindowKind, WindowParams,
    WindowingRequest, popup::PopupNotSupportedError,
};
use gpui_platform_apple::{
    keychain,
    process_info::{self, ProcessInfoObserver},
};
use gpui_util::{ResultExt, new_std_command};
use objc2::{
    Encode, MainThreadMarker, MainThreadOnly, class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Ivar, Sel},
    sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSAppearanceNameVibrantDark,
    NSAppearanceNameVibrantLight, NSApplication, NSApplicationActivationPolicy,
    NSApplicationOcclusionState, NSControlStateValueOn, NSCursor, NSDocumentController,
    NSEventModifierFlags, NSMenu, NSMenuItem, NSModalResponse, NSModalResponseOK, NSOpenPanel,
    NSSavePanel, NSScroller, NSScrollerStyle, NSWorkspace, NSWorkspaceDidWakeNotification,
    NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSActivityOptions, NSArray, NSBundle, NSError, NSInteger, NSProcessInfo, NSString, NSURL,
};
use parking_lot::Mutex;
use semver::Version;
use std::{
    borrow::Cow,
    cell::Cell,
    ffi::{CStr, OsStr, c_void},
    os::{raw::c_char, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    str,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use strum::IntoEnumIterator as _;

const MAC_PLATFORM_IVAR: &CStr = c"platform";
static mut APP_CLASS: *const AnyClass = ptr::null();
static mut APP_DELEGATE_CLASS: *const AnyClass = ptr::null();
static mut MENU_CLASS: *const AnyClass = ptr::null();

thread_local! {
    static MENU_KEY_LOOKUP: Cell<bool> = const { Cell::new(false) };
}

#[ctor(unsafe)]
unsafe fn build_classes() {
    unsafe {
        let mut menu =
            ClassBuilder::new(c"GPUIMenu", class!(NSMenu)).expect("failed to register GPUIMenu");
        menu.add_method(
            sel!(performKeyEquivalent:),
            perform_menu_key_equivalent as extern "C-unwind" fn(_, Sel, *mut AnyObject) -> Bool,
        );
        MENU_CLASS = menu.register();

        APP_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIApplication", class!(NSApplication))
                .expect("failed to register GPUIApplication");
            decl.add_ivar::<*mut c_void>(MAC_PLATFORM_IVAR);
            decl.register()
        }
    };
    unsafe {
        APP_DELEGATE_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIApplicationDelegate", class!(NSResponder))
                .expect("failed to register GPUIApplicationDelegate");
            decl.add_ivar::<*mut c_void>(MAC_PLATFORM_IVAR);
            decl.add_method(
                sel!(applicationWillFinishLaunching:),
                will_finish_launching as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(applicationDidFinishLaunching:),
                did_finish_launching as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(applicationShouldHandleReopen:hasVisibleWindows:),
                should_handle_reopen as extern "C-unwind" fn(_, Sel, *mut AnyObject, Bool) -> Bool,
            );
            decl.add_method(
                sel!(applicationWillTerminate:),
                will_terminate as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(handleGPUIMenuItem:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            // Add menu item handlers so that OS save panels have the correct key commands
            decl.add_method(
                sel!(cut:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(copy:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(paste:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(selectAll:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(undo:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(redo:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(validateMenuItem:),
                validate_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject) -> Bool,
            );
            decl.add_method(
                sel!(menuWillOpen:),
                menu_will_open as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(menuNeedsUpdate:),
                menu_needs_update as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(applicationDockMenu:),
                handle_dock_menu as extern "C-unwind" fn(_, Sel, *mut AnyObject) -> *mut AnyObject,
            );
            decl.add_method(
                sel!(application:openURLs:),
                open_urls as extern "C-unwind" fn(_, Sel, *mut AnyObject, *mut AnyObject),
            );

            decl.add_method(
                sel!(onKeyboardLayoutChange:),
                on_keyboard_layout_change as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );

            decl.add_method(
                sel!(onScreenParametersChange:),
                on_screen_parameters_change as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );

            decl.add_method(
                sel!(onSystemSleep:),
                on_system_sleep as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(onSystemWake:),
                on_system_wake as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );

            decl.register()
        }
    }
}

pub struct MacPlatform(Rc<Mutex<MacPlatformState>>, MainThreadMarker);

pub(crate) struct MacPlatformState {
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    renderer_context: renderer::Context,
    initial_window: Option<InitialWindow>,
    headless: bool,
    activation_policy: ActivationPolicy,
    application_created: bool,
    general_pasteboard: Option<Pasteboard>,
    find_pasteboard: Option<Pasteboard>,
    reopen: Option<Box<dyn FnMut()>>,
    on_keyboard_layout_change: Option<Box<dyn FnMut()>>,
    thermal_observer: Option<ProcessInfoObserver>,
    power_mode_observer: Option<ProcessInfoObserver>,
    on_displays_changed: Option<Box<dyn FnMut()>>,
    on_system_sleep: Option<Box<dyn FnMut()>>,
    on_system_wake: Option<Box<dyn FnMut()>>,
    system_power_observers_registered: bool,
    quit: Option<Box<dyn FnMut() -> bool>>,
    menu_command: Option<Box<dyn FnMut(&dyn Action)>>,
    validate_menu_command: Option<Box<dyn FnMut(&dyn Action) -> bool>>,
    will_open_menu: Option<Box<dyn FnMut()>>,
    app_menu_actions: MenuActions,
    dock_menu_actions: MenuActions,
    windows_menu: Option<WindowsMenu>,
    open_urls: Option<Box<dyn FnMut(Vec<String>)>>,
    finish_launching: Option<Box<dyn FnOnce()>>,
    dock_menu: Option<Retained<NSMenu>>,
    menus: Option<Vec<OwnedMenu>>,
    keyboard_mapper: Rc<MacKeyboardMapper>,
    /// Mirrors `[NSCursor setHiddenUntilMouseMoves:]` state, which AppKit doesn't expose.
    cursor_visible: Arc<AtomicBool>,
    system_notifications: crate::system_notifications::SystemNotificationState,
}

#[derive(Default)]
struct MenuActions {
    first_tag: NSInteger,
    actions: Vec<MenuAction>,
}

struct MenuAction {
    action: Box<dyn Action>,
    gpui_handles_key: bool,
}

#[derive(Clone)]
struct WindowsMenu {
    native: Retained<NSMenu>,
    first_group: Vec<Retained<NSMenuItem>>,
}

impl WindowsMenu {
    fn new(native: Retained<NSMenu>) -> Self {
        let mut first_group = native.itemArray().to_vec();
        if let Some(separator) = first_group.iter().position(|item| item.isSeparatorItem()) {
            first_group.truncate(separator + 1);
        }
        Self {
            native,
            first_group,
        }
    }

    fn order_first_group(&self) {
        for (index, item) in self.first_group.iter().enumerate() {
            let index = index as NSInteger;
            let current = self.native.indexOfItem(item);
            if current >= 0 && current != index {
                self.native.removeItem(item);
                self.native.insertItem_atIndex(item, index);
            }
        }
    }
}

impl MenuActions {
    fn next_tag(&self) -> NSInteger {
        self.first_tag
            .checked_add(self.actions.len() as NSInteger)
            .expect("menu action tags exhausted")
    }

    fn add(&mut self, action: &dyn Action, gpui_handles_key: bool) -> NSInteger {
        let tag = self.next_tag();
        self.actions.push(MenuAction {
            action: action.boxed_clone(),
            gpui_handles_key,
        });
        tag
    }

    fn get(&self, tag: NSInteger) -> Option<&MenuAction> {
        let index = usize::try_from(tag.checked_sub(self.first_tag)?).ok()?;
        self.actions.get(index)
    }
}

impl MacPlatformState {
    fn next_menu_action_tag(&self) -> NSInteger {
        self.app_menu_actions
            .next_tag()
            .max(self.dock_menu_actions.next_tag())
            .max(1)
    }

    fn menu_action(&self, tag: NSInteger) -> Option<&MenuAction> {
        self.app_menu_actions
            .get(tag)
            .or_else(|| self.dock_menu_actions.get(tag))
    }
}

struct MenuBuild<'a> {
    delegate: *mut AnyObject,
    keymap: &'a Keymap,
    actions: MenuActions,
    services_menu: Option<Retained<NSMenu>>,
    windows_menu: Option<WindowsMenu>,
}

impl<'a> MenuBuild<'a> {
    fn new(delegate: *mut AnyObject, keymap: &'a Keymap, first_tag: NSInteger) -> Self {
        Self {
            delegate,
            keymap,
            actions: MenuActions {
                first_tag,
                actions: Vec::new(),
            },
            services_menu: None,
            windows_menu: None,
        }
    }
}

struct MenuKeyEquivalent<'a> {
    key: Cow<'a, str>,
    mask: NSEventModifierFlags,
    gpui_handles_key: bool,
}

fn menu_key_equivalent<'a>(
    keymap: &'a Keymap,
    action: &'a dyn Action,
    editor_action: bool,
) -> Option<MenuKeyEquivalent<'a>> {
    keymap.bindings_for_action(action).find_map(|binding| {
        let [keystroke] = binding.keystrokes() else {
            return None;
        };
        let modifiers = keystroke.modifiers();
        if modifiers.function {
            return None;
        }

        let key = key_to_menu_equivalent(keystroke.key());
        if key.encode_utf16().count() != 1 {
            return None;
        }

        let mut mask = NSEventModifierFlags::empty();
        for (modifier, flag) in [
            (modifiers.platform, NSEventModifierFlags::Command),
            (modifiers.control, NSEventModifierFlags::Control),
            (modifiers.alt, NSEventModifierFlags::Option),
            (modifiers.shift, NSEventModifierFlags::Shift),
        ] {
            if modifier {
                mask |= flag;
            }
        }
        let gpui_handles_key = binding.is_menu_only()
            || binding.predicate().as_deref().is_some_and(|context| {
                !(editor_action
                    && matches!(context, KeyBindingContextPredicate::Identifier(name)
                        if matches!(name.as_ref(), "Input" | "Editor")))
            });
        Some(MenuKeyEquivalent {
            key,
            mask,
            gpui_handles_key,
        })
    })
}

extern "C-unwind" fn perform_menu_key_equivalent(
    this: &AnyObject,
    _: Sel,
    event: *mut AnyObject,
) -> Bool {
    MENU_KEY_LOOKUP.with(|lookup| {
        let prev = lookup.replace(true);
        let performed =
            unsafe { msg_send![super(this, class!(NSMenu)), performKeyEquivalent: event] };
        lookup.set(prev);
        performed
    })
}

/// The activation policy that stands for a windowing mode: an app is headless while it has no
/// Dock icon or menu bar.
fn activation_policy_for(request: &WindowingRequest) -> ActivationPolicy {
    match request {
        WindowingRequest::Headless => ActivationPolicy::Accessory,
        WindowingRequest::Windowed(_) => ActivationPolicy::Regular,
    }
}

fn native_activation_policy(policy: ActivationPolicy) -> NSApplicationActivationPolicy {
    match policy {
        ActivationPolicy::Regular => NSApplicationActivationPolicy::Regular,
        ActivationPolicy::Accessory => NSApplicationActivationPolicy::Accessory,
    }
}

enum InitialWindow {
    Preparing(Task<Result<renderer::PreparedRenderer>>),
    Ready(Option<Result<renderer::PreparedRenderer>>),
}

fn launch_when_ready(
    mut preparation: Task<Result<renderer::PreparedRenderer>>,
    executor: &ForegroundExecutor,
    launch: impl FnOnce(Result<renderer::PreparedRenderer>) + 'static,
) {
    if let Some(result) = (&mut preparation).now_or_never() {
        launch(result);
    } else {
        executor
            .spawn(async move { launch(preparation.await) })
            .detach();
    }
}

impl MacPlatform {
    pub fn with_initial_window() -> Self {
        let platform = Self::new(false);
        let renderer = platform
            .background_executor()
            .spawn(async { autoreleasepool(|_| renderer::PreparedRenderer::new()) });
        platform.0.lock().initial_window = Some(InitialWindow::Preparing(renderer));
        platform
    }

    pub fn new(headless: bool) -> Self {
        let marker = main_thread_marker().expect("Mac platform not created on main thread");
        let dispatcher = Arc::new(AppleDispatcher::new());

        #[cfg(feature = "font-kit")]
        let text_system = Arc::new(gpui_platform_apple::AppleTextSystem::new());

        #[cfg(not(feature = "font-kit"))]
        let text_system = {
            if !headless {
                log::warn!(
                    "gpui_platform_macos was compiled without the `font-kit` feature, so no text will be rendered."
                );
            }
            Arc::new(gpui::NoopTextSystem::new())
        };

        let state = Mutex::new(MacPlatformState {
            headless,
            activation_policy: ActivationPolicy::Regular,
            application_created: false,
            text_system,
            background_executor: BackgroundExecutor::new(dispatcher.clone()),
            foreground_executor: ForegroundExecutor::new(dispatcher),
            renderer_context: renderer::Context::default(),
            initial_window: None,
            general_pasteboard: Pasteboard::general(),
            find_pasteboard: Pasteboard::find(),
            reopen: None,
            quit: None,
            menu_command: None,
            validate_menu_command: None,
            will_open_menu: None,
            app_menu_actions: MenuActions::default(),
            dock_menu_actions: MenuActions::default(),
            windows_menu: None,
            open_urls: None,
            finish_launching: None,
            dock_menu: None,
            on_keyboard_layout_change: None,
            thermal_observer: None,
            power_mode_observer: None,
            on_displays_changed: None,
            on_system_sleep: None,
            on_system_wake: None,
            system_power_observers_registered: false,
            menus: None,
            keyboard_mapper: Rc::default(),
            cursor_visible: Arc::new(AtomicBool::new(true)),
            system_notifications: crate::system_notifications::SystemNotificationState::new(),
        });
        Self(Rc::new(state), marker)
    }

    unsafe fn create_menu_bar(
        &self,
        menus: &[Menu],
        build: &mut MenuBuild<'_>,
    ) -> Retained<NSMenu> {
        unsafe {
            let application_menu: Retained<NSMenu> = msg_send![MENU_CLASS, new];
            application_menu.setAutoenablesItems(false);
            let _: () = msg_send![&application_menu, setDelegate: build.delegate];

            let explicit_window_menu = menus.iter().any(|menu| menu.window_menu);
            for config in menus {
                let menu = self.create_submenu(config, build, true);
                let item = NSMenuItem::new(self.1);
                item.setTitle(&menu.title());
                item.setSubmenu(Some(&menu));
                application_menu.addItem(&item);
                item.setEnabled(!config.disabled);

                if config.window_menu || (!explicit_window_menu && config.name == "Window") {
                    build.windows_menu = Some(WindowsMenu::new(menu));
                }
            }

            application_menu
        }
    }

    unsafe fn create_dock_menu(
        &self,
        menu_items: Vec<MenuItem>,
        build: &mut MenuBuild<'_>,
    ) -> Retained<NSMenu> {
        unsafe {
            let dock_menu = NSMenu::new(self.1);
            let _: () = msg_send![&dock_menu, setDelegate: build.delegate];
            for item in &menu_items {
                dock_menu.addItem(&self.create_menu_item(item, build, true));
            }

            dock_menu
        }
    }

    unsafe fn create_submenu(
        &self,
        config: &Menu,
        build: &mut MenuBuild<'_>,
        enabled: bool,
    ) -> Retained<NSMenu> {
        unsafe {
            let menu = NSMenu::new(self.1);
            menu.setTitle(&NSString::from_str(&config.name));
            let _: () = msg_send![&menu, setDelegate: build.delegate];
            for item in &config.items {
                menu.addItem(&self.create_menu_item(item, build, enabled && !config.disabled));
            }
            menu
        }
    }

    unsafe fn create_menu_item(
        &self,
        item: &MenuItem,
        build: &mut MenuBuild<'_>,
        enabled: bool,
    ) -> Retained<NSMenuItem> {
        unsafe {
            match item {
                MenuItem::Separator => NSMenuItem::separatorItem(self.1),
                MenuItem::Action {
                    name,
                    action,
                    os_action,
                    checked,
                    disabled,
                } => {
                    let (selector, editor_action) = match os_action {
                        Some(OsAction::Cut) => (sel!(cut:), true),
                        Some(OsAction::Copy) => (sel!(copy:), true),
                        Some(OsAction::Paste) => (sel!(paste:), true),
                        Some(OsAction::SelectAll) => (sel!(selectAll:), true),
                        Some(OsAction::Undo | OsAction::Redo) => (sel!(handleGPUIMenuItem:), true),
                        Some(OsAction::About) => (sel!(orderFrontStandardAboutPanel:), false),
                        Some(OsAction::BringAllToFront) => (sel!(arrangeInFront:), false),
                        Some(OsAction::StartDictation) => (sel!(startDictation:), false),
                        Some(OsAction::ShowCharacterPalette) => {
                            (sel!(orderFrontCharacterPalette:), false)
                        }
                        None => (sel!(handleGPUIMenuItem:), false),
                    };
                    let equivalent =
                        menu_key_equivalent(build.keymap, action.as_ref(), editor_action);
                    let key = equivalent
                        .as_ref()
                        .map_or("", |equivalent| equivalent.key.as_ref());
                    let enabled = enabled && !disabled;
                    let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(self.1),
                        &NSString::from_str(name),
                        enabled.then_some(selector),
                        &NSString::from_str(key),
                    );

                    if let Some(equivalent) = &equivalent {
                        if Self::os_version() >= Version::new(12, 0, 0) {
                            item.setAllowsAutomaticKeyEquivalentLocalization(false);
                        }
                        item.setKeyEquivalentModifierMask(equivalent.mask);
                    }
                    if *checked {
                        item.setState(NSControlStateValueOn);
                    }
                    item.setEnabled(enabled);
                    if enabled && (os_action.is_none() || editor_action) {
                        item.setTag(build.actions.add(
                            action.as_ref(),
                            equivalent.is_some_and(|key| key.gpui_handles_key),
                        ));
                    }
                    item
                }
                MenuItem::Submenu(config) => {
                    let item = NSMenuItem::new(self.1);
                    let submenu = self.create_submenu(config, build, enabled);
                    item.setSubmenu(Some(&submenu));
                    item.setEnabled(enabled && !config.disabled);
                    item.setTitle(&submenu.title());
                    item
                }
                MenuItem::SystemMenu(OsMenu { name, menu_type }) => {
                    let item = NSMenuItem::new(self.1);
                    let submenu = NSMenu::new(self.1);
                    let title = NSString::from_str(name);
                    submenu.setTitle(&title);
                    let _: () = msg_send![&submenu, setDelegate: build.delegate];
                    item.setSubmenu(Some(&submenu));
                    item.setTitle(&title);
                    item.setEnabled(enabled);

                    match menu_type {
                        SystemMenuType::Services => build.services_menu = Some(submenu),
                    }

                    item
                }
            }
        }
    }

    fn os_version() -> Version {
        let version = NSProcessInfo::processInfo().operatingSystemVersion();
        Version::new(
            version.majorVersion as u64,
            version.minorVersion as u64,
            version.patchVersion as u64,
        )
    }

    // Before the app finishes launching there is no delegate yet;
    // `did_finish_launching` registers the observers then.
    fn ensure_system_power_observers(&self) {
        {
            let state = self.0.lock();
            if state.system_power_observers_registered
                || (state.initial_window.is_some() && !state.application_created)
            {
                return;
            }
        }

        // The shared application must be created through `APP_CLASS`, or `run`
        // finds a plain `NSApplication` without the `platform` ivar; only the
        // delegate lookup goes through the typed binding.
        // SAFETY: APP_CLASS is registered during startup and `sharedApplication`
        // returns a live NSApplication instance.
        let delegate = unsafe {
            let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
            (*(app as *const NSApplication)).delegate()
        };
        if let Some(delegate) = delegate {
            register_system_power_observers(delegate.as_ref());
            self.0.lock().system_power_observers_registered = true;
        }
    }
}

impl Platform for MacPlatform {
    fn platform_info(&self) -> gpui::PlatformInfo {
        gpui::PlatformInfo {
            os: gpui::OperatingSystem::Mac,
            target: gpui::PlatformTarget::Native,
        }
    }

    fn background_executor(&self) -> BackgroundExecutor {
        self.0.lock().background_executor.clone()
    }

    fn foreground_executor(&self) -> gpui::ForegroundExecutor {
        self.0.lock().foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.0.lock().text_system.clone()
    }

    fn opening_initial_window(&self) -> bool {
        let state = self.0.lock();
        state.application_created && state.initial_window.is_some()
    }

    fn run(&self, on_finish_launching: Box<dyn FnOnce()>) {
        let mut state = self.0.lock();
        if state.headless {
            drop(state);
            on_finish_launching();
            unsafe { CFRunLoopRun() };
        } else {
            state.finish_launching = Some(on_finish_launching);
            drop(state);
        }

        unsafe {
            let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
            // An accessory app must not register in the Dock during launch, so its
            // policy has to precede the run loop. `Regular` is applied in
            // `did_finish_launching` instead: setting it this early leaves the menu
            // bar of an unbundled app launched from a terminal unclickable.
            let policy = {
                let mut state = self.0.lock();
                state.application_created = true;
                state.activation_policy
            };
            if policy == ActivationPolicy::Accessory {
                let _: Bool = msg_send![app, setActivationPolicy: native_activation_policy(policy)];
            }
            let app_delegate: *mut AnyObject = msg_send![APP_DELEGATE_CLASS, new];
            let _: () = msg_send![app, setDelegate: app_delegate];

            let self_ptr = self as *const Self as *mut c_void;
            mac_platform_ivar(&*app)
                .load_ptr::<*mut c_void>(&*app)
                .write(self_ptr);
            mac_platform_ivar(&*app_delegate)
                .load_ptr::<*mut c_void>(&*app_delegate)
                .write(self_ptr);

            let initial = self.0.lock().initial_window.take();
            if let Some(InitialWindow::Preparing(preparation)) = initial {
                let state = self.0.clone();
                let launch = state.lock().finish_launching.take();
                if let Some(launch) = launch {
                    launch_when_ready(preparation, &self.foreground_executor(), move |result| {
                        state.lock().initial_window = Some(InitialWindow::Ready(Some(result)));
                        autoreleasepool(|_| {
                            launch();
                            let _: () = msg_send![class!(CATransaction), flush];
                        });
                        state.lock().initial_window = None;
                    });
                }
            }

            autoreleasepool(|_| {
                let _: () = msg_send![app, run];
            });

            mac_platform_ivar(&*app)
                .load_ptr::<*mut c_void>(&*app)
                .write(ptr::null_mut());
            let app_delegate: *mut AnyObject = msg_send![app, delegate];
            mac_platform_ivar(&*app_delegate)
                .load_ptr::<*mut c_void>(&*app_delegate)
                .write(ptr::null_mut());
        }
        self.0.lock().application_created = false;
    }

    fn quit(&self) {
        // Quitting the app causes us to close windows, which invokes `Window::on_close` callbacks
        // synchronously before this method terminates. If we call `Platform::quit` while holding a
        // borrow of the app state (which most of the time we will do), we will end up
        // double-borrowing the app state in the `on_close` callbacks for our open windows. To solve
        // this, we make quitting the application asynchronous so that we aren't holding borrows to
        // the app state on the stack when we actually terminate the app.

        unsafe {
            DispatchQueue::main().exec_async_f(ptr::null_mut(), quit);
        }

        extern "C" fn quit(_: *mut c_void) {
            unsafe {
                let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                let _: () = msg_send![app, terminate: ptr::null_mut::<AnyObject>()];
            }
        }
    }

    fn restart(&self, binary_path: Option<PathBuf>, arguments: Vec<std::ffi::OsString>) {
        use std::os::unix::process::CommandExt as _;

        let app_pid = std::process::id().to_string();
        let app_path = binary_path
            .or_else(|| {
                self.app_path()
                    .ok()
                    // When the app is not bundled, `app_path` returns the
                    // directory containing the executable. Disregard this
                    // and get the path to the executable itself.
                    .and_then(|path| (path.extension()?.to_str()? == "app").then_some(path))
            })
            .unwrap_or_else(|| std::env::current_exe().unwrap());

        // Wait until this process has exited and then re-open this path.
        let script = r#"
            while kill -0 $0 2> /dev/null; do
                sleep 0.1
            done
            app_path="$1"
            shift
            if (($# > 0)); then
                open "$app_path" --args "$@"
            else
                open "$app_path"
            fi
        "#;

        #[allow(
            clippy::disallowed_methods,
            reason = "We are restarting ourselves, using std command thus is fine"
        )]
        let restart_process = new_std_command("/bin/bash")
            .arg("-c")
            .arg(script)
            .arg(app_pid)
            .arg(app_path)
            .args(arguments)
            .process_group(0)
            .spawn();

        match restart_process {
            Ok(_) => self.quit(),
            Err(e) => log::error!("failed to spawn restart script: {:?}", e),
        }
    }

    #[allow(deprecated)]
    fn activate(&self, ignoring_other_apps: bool) {
        let app = NSApplication::sharedApplication(self.1);
        app.activateIgnoringOtherApps(ignoring_other_apps);
    }

    fn set_activation_policy(&self, policy: ActivationPolicy) {
        let mut state = self.0.lock();
        state.activation_policy = policy;
        let should_apply = state.application_created && !state.headless;
        drop(state);
        if should_apply {
            unsafe {
                let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
                let _: Bool = msg_send![app, setActivationPolicy: native_activation_policy(policy)];
            }
        }
    }

    fn set_initial_windowing(&self, request: WindowingRequest) {
        self.set_activation_policy(activation_policy_for(&request));
    }

    fn request_windowing(&self, request: WindowingRequest) -> Task<Result<()>> {
        let state = self.0.lock();
        if state.headless {
            return Task::ready(Err(anyhow!(
                "a platform created headless has no application to switch windowing modes"
            )));
        }
        let policy = activation_policy_for(&request);
        if state.activation_policy == policy {
            return Task::ready(Err(match request {
                WindowingRequest::Headless => anyhow!("already headless"),
                WindowingRequest::Windowed(_) => anyhow!("already windowed"),
            }));
        }
        drop(state);
        self.set_activation_policy(policy);
        Task::ready(Ok(()))
    }

    fn graphical_environment(&self) -> Option<GraphicalEnvironment> {
        let state = self.0.lock();
        (!state.headless && state.activation_policy == ActivationPolicy::Regular)
            .then(GraphicalEnvironment::detect)
    }

    fn hide(&self) {
        NSApplication::sharedApplication(self.1).hide(None);
    }

    fn hide_other_apps(&self) {
        NSApplication::sharedApplication(self.1).hideOtherApplications(None);
    }

    fn unhide_other_apps(&self) {
        NSApplication::sharedApplication(self.1).unhideAllApplications(None);
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        MacDisplay::primary().map(|display| Rc::new(display) as Rc<_>)
    }

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        {
            let state = self.0.lock();
            if state.initial_window.is_some() && !state.application_created {
                return Vec::new();
            }
        }
        MacDisplay::all()
            .map(|screen| Rc::new(screen) as Rc<_>)
            .collect()
    }

    fn on_displays_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().on_displays_changed = Some(callback);
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        MacWindow::active_window()
    }

    // Returns the windows ordered front-to-back, meaning that the active
    // window is the first one in the returned vec.
    fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        Some(MacWindow::ordered_windows())
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        // Native popups are not implemented on macOS yet. Rejecting lets callers fall back to
        // gpui's in-window popovers.
        if let WindowKind::AnchoredPopup(_) = options.kind {
            return Err(PopupNotSupportedError.into());
        }

        let (cursor_visible, foreground_executor, background_executor, renderer_context, prepared) = {
            let mut guard = self.0.lock();
            let prepared = match &mut guard.initial_window {
                Some(InitialWindow::Preparing(_)) => {
                    return Err(anyhow!("cannot open a window before application startup"));
                }
                Some(InitialWindow::Ready(renderer)) => renderer.take(),
                None => None,
            };
            (
                guard.cursor_visible.clone(),
                guard.foreground_executor.clone(),
                guard.background_executor.clone(),
                guard.renderer_context.clone(),
                prepared,
            )
        };
        let prepared = prepared.unwrap_or_else(renderer::PreparedRenderer::new)?;
        let renderer = prepared.create_renderer(renderer_context, false, options.use_display_p3);

        let is_fullscreen = matches!(options.window_bounds, gpui::WindowBounds::Fullscreen(_));
        let window = MacWindow::open(
            handle,
            options,
            cursor_visible,
            foreground_executor,
            background_executor,
            renderer,
            self.1,
        )?;
        if is_fullscreen {
            window.toggle_fullscreen();
        }
        Ok(Box::new(window))
    }

    fn window_appearance(&self) -> WindowAppearance {
        unsafe {
            let app = NSApplication::sharedApplication(self.1);
            let appearance: Option<Retained<NSAppearance>> = msg_send![&app, effectiveAppearance];
            crate::window_appearance::window_appearance_from_native(appearance.as_deref())
        }
    }

    fn set_window_appearance(&self, appearance: Option<WindowAppearance>) {
        unsafe {
            let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
            // `None` clears the override by setting a nil appearance, so the app
            // falls back to tracking the system-wide light/dark setting.
            let ns_appearance = appearance.and_then(|appearance| {
                let name = match appearance {
                    WindowAppearance::Light => NSAppearanceNameAqua,
                    WindowAppearance::Dark => NSAppearanceNameDarkAqua,
                    WindowAppearance::VibrantLight => NSAppearanceNameVibrantLight,
                    WindowAppearance::VibrantDark => NSAppearanceNameVibrantDark,
                };
                NSAppearance::appearanceNamed(name)
            });
            let _: () = msg_send![app, setAppearance: ns_appearance.as_deref()];
        }
    }

    fn open_url(&self, url: &str) {
        let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else {
            log::error!("Failed to create NSURL from string: {url}");
            return;
        };
        NSWorkspace::sharedWorkspace().openURL(&url);
    }

    fn register_url_scheme(&self, scheme: &str) -> Task<anyhow::Result<()>> {
        // API only available post Monterey
        // https://developer.apple.com/documentation/appkit/nsworkspace/3753004-setdefaultapplicationaturl
        let (done_tx, done_rx) = oneshot::channel();
        if Self::os_version() < Version::new(12, 0, 0) {
            return Task::ready(Err(anyhow!(
                "macOS 12.0 or later is required to register URL schemes"
            )));
        }

        let Some(bundle_id) = NSBundle::mainBundle().bundleIdentifier() else {
            return Task::ready(Err(anyhow!("Can only register URL scheme in bundled apps")));
        };

        let workspace = NSWorkspace::sharedWorkspace();
        let Some(app) = workspace.URLForApplicationWithBundleIdentifier(&bundle_id) else {
            return Task::ready(Err(anyhow!(
                "Cannot register URL scheme until app is installed"
            )));
        };

        let scheme = NSString::from_str(scheme);

        let done_tx = Cell::new(Some(done_tx));
        let handler = RcBlock::new(move |error: *mut NSError| {
            let result = if let Some(error) = unsafe { error.as_ref() } {
                Err(anyhow!(
                    "Failed to register: {}",
                    error.localizedDescription()
                ))
            } else {
                Ok(())
            };

            if let Some(done_tx) = done_tx.take() {
                _ = done_tx.send(result);
            }
        });

        workspace.setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
            &app,
            &scheme,
            Some(&handler),
        );

        self.background_executor().spawn(async { done_rx.await? })
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        self.0.lock().open_urls = Some(callback);
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        let (done_tx, done_rx) = oneshot::channel();
        self.foreground_executor()
            .spawn(async move {
                // AppKit can return nil despite the nonnull annotation used by objc2's
                // generated binding. This runs on the main thread via the foreground executor.
                // TODO: Switch back to NSOpenPanel::openPanel when objc2-app-kit 0.4
                // is published and adopted; it fixes the return type to be nullable:
                // https://github.com/madsmtm/objc2/commit/b92857df57aa85dc41e9887534b1ccfa3fe902e4
                let panel: Option<Retained<NSOpenPanel>> =
                    unsafe { msg_send![class!(NSOpenPanel), openPanel] };
                let Some(panel) = panel else {
                    // The receiver may have been dropped while the panel was being created.
                    _ = done_tx.send(Err(anyhow!("macOS could not create the open dialog")));
                    return;
                };
                panel.setCanChooseDirectories(options.directories);
                panel.setCanChooseFiles(options.files);
                panel.setAllowsMultipleSelection(options.multiple);

                panel.setCanCreateDirectories(true);
                panel.setResolvesAliases(false);

                let done_tx = Cell::new(Some(done_tx));
                let handler = RcBlock::new({
                    let panel = panel.clone();
                    move |response: NSModalResponse| {
                        let Some(done_tx) = done_tx.take() else {
                            return;
                        };

                        let result = (response == NSModalResponseOK).then(|| {
                            panel
                                .URLs()
                                .iter()
                                .filter(|url| url.isFileURL())
                                .filter_map(|url| url.to_file_path())
                                .collect::<Vec<_>>()
                        });
                        _ = done_tx.send(Ok(result));
                    }
                });

                if let Some(prompt) = options.prompt {
                    panel.setPrompt(Some(&NSString::from_str(prompt.as_str())));
                }

                panel.beginWithCompletionHandler(&handler);
            })
            .detach();
        done_rx
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let url = NSURL::from_directory_path(directory);
        let suggested_name = suggested_name.map(NSString::from_str);
        let (done_tx, done_rx) = oneshot::channel();
        self.foreground_executor()
            .spawn(async move {
                // Like openPanel, savePanel may return nil despite its nonnull annotation.
                // The foreground executor ensures this call runs on the main thread.
                // TODO: Switch back to NSSavePanel::savePanel when objc2-app-kit 0.4
                // is published and adopted; it fixes the return type to be nullable:
                // https://github.com/madsmtm/objc2/commit/b92857df57aa85dc41e9887534b1ccfa3fe902e4
                let panel: Option<Retained<NSSavePanel>> =
                    unsafe { msg_send![class!(NSSavePanel), savePanel] };
                let Some(panel) = panel else {
                    // The receiver may have been dropped while the panel was being created.
                    _ = done_tx.send(Err(anyhow!("macOS could not create the save dialog")));
                    return;
                };
                panel.setDirectoryURL(url.as_deref());

                if let Some(suggested_name) = suggested_name {
                    panel.setNameFieldStringValue(&suggested_name);
                }

                let done_tx = Cell::new(Some(done_tx));
                let handler = RcBlock::new({
                    let panel = panel.clone();
                    move |response: NSModalResponse| {
                        let Some(done_tx) = done_tx.take() else {
                            return;
                        };

                        let result = if response == NSModalResponseOK {
                            panel
                                .URL()
                                .filter(|url| url.isFileURL())
                                .and_then(|url| url.to_file_path())
                                .map(|mut path| {
                                    let Some(filename) = path.file_name() else {
                                        return path;
                                    };
                                    let chunks = filename
                                        .as_bytes()
                                        .split(|&b| b == b'.')
                                        .collect::<Vec<_>>();

                                    // https://github.com/zed-industries/zed/issues/16969
                                    // Workaround a bug in macOS Sequoia that adds an extra file-extension
                                    // sometimes. e.g. `a.sql` becomes `a.sql.s` or `a.txtx` becomes `a.txtx.txt`
                                    //
                                    // This is conditional on OS version because I'd like to get rid of it, so that
                                    // you can manually create a file called `a.sql.s`. That said it seems better
                                    // to break that use-case than breaking `a.sql`.
                                    if let &[_, second, third] = chunks.as_slice()
                                        && second.starts_with(third)
                                        && Self::os_version() >= Version::new(15, 0, 0)
                                    {
                                        path.set_extension("");
                                    }

                                    path
                                })
                        } else {
                            None
                        };

                        _ = done_tx.send(Ok(result));
                    }
                });

                panel.beginWithCompletionHandler(&handler);
            })
            .detach();

        done_rx
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        true
    }

    fn reveal_path(&self, path: &Path) {
        let path = path.to_path_buf();
        self.0
            .lock()
            .background_executor
            .spawn(async move {
                let full_path = NSString::from_str(path.to_str().unwrap_or(""));
                let root_full_path = NSString::from_str("");
                NSWorkspace::sharedWorkspace()
                    .selectFile_inFileViewerRootedAtPath(Some(&full_path), &root_full_path);
            })
            .detach();
    }

    fn open_with_system(&self, path: &Path) {
        let path = path.to_owned();
        self.0
            .lock()
            .background_executor
            .spawn(async move {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "running on a background thread, so blocking is fine"
                )]
                new_std_command("open")
                    .arg("--")
                    .arg(path)
                    .status()
                    .context("invoking open command")
                    .log_err();
            })
            .detach();
    }

    fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.lock().quit = Some(callback);
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().reopen = Some(callback);
    }

    fn on_keyboard_layout_change(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().on_keyboard_layout_change = Some(callback);
    }

    fn on_app_menu_action(&self, callback: Box<dyn FnMut(&dyn Action)>) {
        self.0.lock().menu_command = Some(callback);
    }

    fn on_will_open_app_menu(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().will_open_menu = Some(callback);
    }

    fn on_validate_app_menu_command(&self, callback: Box<dyn FnMut(&dyn Action) -> bool>) {
        self.0.lock().validate_menu_command = Some(callback);
    }

    fn on_thermal_state_change(&self, callback: Box<dyn FnMut()>) {
        let observer = process_info::observe_thermal_state(&self.foreground_executor(), callback);
        self.0.lock().thermal_observer = Some(observer);
    }

    fn on_system_sleep(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().on_system_sleep = Some(callback);
        self.ensure_system_power_observers();
    }

    fn on_power_mode_change(&self, callback: Box<dyn FnMut()>) {
        let observer = process_info::observe_power_mode(&self.foreground_executor(), callback);
        self.0.lock().power_mode_observer = Some(observer);
    }

    fn on_system_wake(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().on_system_wake = Some(callback);
        self.ensure_system_power_observers();
    }

    fn debug_state(&self) -> serde_json::Value {
        let app = NSApplication::sharedApplication(self.1);
        let key_window: *mut AnyObject = unsafe { msg_send![&*app, keyWindow] };
        let main_window: *mut AnyObject = unsafe { msg_send![&*app, mainWindow] };
        let window_number = |window: *mut AnyObject| -> Option<isize> {
            (!window.is_null()).then(|| unsafe { msg_send![window, windowNumber] })
        };
        // AppKit's cursor for this app, mapped back to the style GPUI would
        // have set it from. `None` when it is not one GPUI sets.
        let current_cursor = Retained::as_ptr(&NSCursor::currentCursor()).cast::<AnyObject>();
        let current_cursor_style = CursorStyle::iter().find(|style| {
            // SAFETY: The platform is only used on the main thread.
            let cursor = unsafe { crate::window::native_cursor(*style) };
            ptr::eq(cursor, current_cursor)
        });
        serde_json::json!({
            "current_cursor_style": current_cursor_style,
            "app_is_active": app.isActive(),
            "app_is_hidden": app.isHidden(),
            "app_occlusion_state_visible": app
                .occlusionState()
                .contains(NSApplicationOcclusionState::Visible),
            "key_window_number": window_number(key_window),
            "main_window_number": window_number(main_window),
            "low_power_mode": NSProcessInfo::processInfo().isLowPowerModeEnabled(),
        })
    }

    fn thermal_state(&self) -> ThermalState {
        process_info::thermal_state()
    }

    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<ActivityGuard>> {
        Task::ready(Ok(AppleActivity::begin(
            reason,
            NSActivityOptions::UserInitiated,
        )))
    }

    fn prevent_display_sleep(&self, reason: &str) -> Task<Result<ActivityGuard>> {
        Task::ready(Ok(AppleActivity::begin(
            reason,
            NSActivityOptions::IdleDisplaySleepDisabled,
        )))
    }

    fn power_mode(&self) -> PowerMode {
        process_info::power_mode()
    }

    fn show_system_notification(&self, notification: gpui::SystemNotification) {
        let mut state = self.0.lock();
        let foreground_executor = state.foreground_executor.clone();
        let background_executor = state.background_executor.clone();
        state
            .system_notifications
            .send(
                &foreground_executor,
                &background_executor,
                NotificationCommand::Show(notification),
            )
            .detach();
    }

    fn dismiss_system_notification(&self, tag: &str) -> Task<()> {
        let mut state = self.0.lock();
        let foreground_executor = state.foreground_executor.clone();
        let background_executor = state.background_executor.clone();
        state.system_notifications.send(
            &foreground_executor,
            &background_executor,
            NotificationCommand::Dismiss(gpui::SharedString::from(tag.to_owned())),
        )
    }

    fn on_system_notification_response(
        &self,
        callback: Box<dyn FnMut(gpui::SystemNotificationResponse)>,
    ) {
        let mut state = self.0.lock();
        let executor = state.foreground_executor.clone();
        state.system_notifications.on_response(&executor, callback);
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(self.0.lock().keyboard_mapper.layout.clone())
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        self.0.lock().keyboard_mapper.clone()
    }

    fn app_path(&self) -> Result<PathBuf> {
        unsafe {
            let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
            anyhow::ensure!(!bundle.is_null(), "app is not running inside a bundle");
            let path: *mut AnyObject = msg_send![bundle, bundlePath];
            anyhow::ensure!(!path.is_null(), "app bundle has no path");
            Ok(PathBuf::from(path.to_str()))
        }
    }

    fn set_menus(&self, menus: Vec<Menu>, keymap: &Keymap) {
        unsafe {
            let app: Retained<NSApplication> = msg_send![APP_CLASS, sharedApplication];
            let delegate: *mut AnyObject = msg_send![&app, delegate];
            let mut state = self.0.lock();
            let mut build = MenuBuild::new(delegate, keymap, state.next_menu_action_tag());
            let menu = self.create_menu_bar(&menus, &mut build);
            state.app_menu_actions = build.actions;
            state.windows_menu = build.windows_menu.clone();
            state.menus = Some(menus.into_iter().map(Menu::owned).collect());
            drop(state);
            app.setServicesMenu(build.services_menu.as_deref());
            app.setWindowsMenu(build.windows_menu.as_ref().map(|menu| &*menu.native));
            app.setMainMenu(Some(&menu));
            if let Some(windows_menu) = build.windows_menu {
                windows_menu.order_first_group();
            }
        }
    }

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        self.0.lock().menus.clone()
    }

    fn set_dock_menu(&self, menu: Vec<MenuItem>, keymap: &Keymap) {
        unsafe {
            let app: Retained<NSApplication> = msg_send![APP_CLASS, sharedApplication];
            let delegate: *mut AnyObject = msg_send![&app, delegate];
            let mut state = self.0.lock();
            let mut build = MenuBuild::new(delegate, keymap, state.next_menu_action_tag());
            state.dock_menu = Some(self.create_dock_menu(menu, &mut build));
            state.dock_menu_actions = build.actions;
            drop(state);
            if let Some(services_menu) = build.services_menu {
                app.setServicesMenu(Some(&services_menu));
            }
        }
    }

    fn add_recent_document(&self, path: &Path) {
        if let Some(path_str) = path.to_str() {
            let document_controller = NSDocumentController::sharedDocumentController(self.1);
            let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
            document_controller.noteNewRecentDocumentURL(&url);
        }
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        unsafe {
            let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
            anyhow::ensure!(!bundle.is_null(), "app is not running inside a bundle");
            let name = ns_string(name);
            let url: *mut AnyObject = msg_send![bundle, URLForAuxiliaryExecutable: name];
            anyhow::ensure!(!url.is_null(), "resource not found");
            ns_url_to_path(url)
        }
    }

    /// Match cursor style to one of the styles available
    /// in macOS's [NSCursor](https://developer.apple.com/documentation/appkit/nscursor).
    fn set_cursor_style(&self, style: CursorStyle) {
        unsafe {
            set_active_window_cursor_style(style);
        }
    }

    fn set_cursor_visibility(&self, visibility: gpui::CursorVisibility) {
        let visible = visibility == gpui::CursorVisibility::Visible;
        let cursor_visible = self.0.lock().cursor_visible.clone();
        if cursor_visible.swap(visible, Ordering::Relaxed) == visible {
            return;
        }
        NSCursor::setHiddenUntilMouseMoves(!visible);
    }

    fn is_cursor_visible(&self) -> bool {
        self.0.lock().cursor_visible.load(Ordering::Relaxed)
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        NSScroller::preferredScrollerStyle(self.1) == NSScrollerStyle::Overlay
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        let state = self.0.lock();
        state.general_pasteboard.as_ref()?.read()
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        let state = self.0.lock();
        if let Some(pasteboard) = &state.general_pasteboard {
            pasteboard.write(item);
        }
    }

    fn read_from_find_pasteboard(&self) -> Option<ClipboardItem> {
        let state = self.0.lock();
        state.find_pasteboard.as_ref()?.read()
    }

    fn write_to_find_pasteboard(&self, item: ClipboardItem) {
        let state = self.0.lock();
        if let Some(pasteboard) = &state.find_pasteboard {
            pasteboard.write(item);
        }
    }

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        self.background_executor()
            .spawn(async move { Ok(keychain::write_credentials(&url, &username, &password)?) })
    }

    fn write_credentials_if_not_exists(
        &self,
        url: &str,
        username: &str,
        password: &[u8],
    ) -> Task<Result<bool>> {
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        self.background_executor().spawn(async move {
            Ok(keychain::write_credentials_if_not_exists(
                &url, &username, &password,
            )?)
        })
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        let url = url.to_string();
        self.background_executor()
            .spawn(async move { Ok(keychain::read_credentials(&url)?) })
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        let url = url.to_string();
        self.background_executor()
            .spawn(async move { Ok(keychain::delete_credentials(&url)?) })
    }
}

unsafe fn get_mac_platform(object: &AnyObject) -> &MacPlatform {
    unsafe {
        let platform_ptr = *mac_platform_ivar(object).load::<*mut c_void>(object);
        assert!(!platform_ptr.is_null());
        &*(platform_ptr as *const MacPlatform)
    }
}

fn mac_platform_ivar(object: &AnyObject) -> &Ivar {
    let ivar = object
        .class()
        .instance_variable(MAC_PLATFORM_IVAR)
        .expect("platform ivar is missing");
    assert!(
        <*mut c_void>::ENCODING.equivalent_to_str(
            ivar.type_encoding()
                .to_str()
                .expect("platform ivar encoding is not UTF-8")
        ),
        "platform ivar has an unexpected type encoding"
    );
    ivar
}

extern "C-unwind" fn will_finish_launching(_this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        let user_defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];

        // The autofill heuristic controller causes slowdown and high CPU usage.
        // We don't know exactly why. This disables the full heuristic controller.
        //
        // Adapted from: https://github.com/ghostty-org/ghostty/pull/8625
        let name = ns_string("NSAutoFillHeuristicControllerEnabled");
        let existing_value: *mut AnyObject = msg_send![user_defaults, objectForKey: name];
        if existing_value.is_null() {
            let false_value: *mut AnyObject = msg_send![class!(NSNumber), numberWithBool: Bool::NO];
            let _: () = msg_send![user_defaults, setObject: false_value, forKey: name];
        }
    }
}

extern "C-unwind" fn did_finish_launching(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
        let policy = get_mac_platform(this).0.lock().activation_policy;
        let _: Bool = msg_send![app, setActivationPolicy: native_activation_policy(policy)];

        let notification_center: *mut AnyObject =
            msg_send![class!(NSNotificationCenter), defaultCenter];
        let name = ns_string("NSTextInputContextKeyboardSelectionDidChangeNotification");
        let _: () = msg_send![notification_center, addObserver: this,
            selector: sel!(onKeyboardLayoutChange:),
            name: name,
            object: ptr::null_mut::<AnyObject>()
        ];

        // Posted when a display is connected, disconnected, rearranged, or
        // changes mode, which includes its refresh rate.
        let _: () = msg_send![notification_center, addObserver: this,
            selector: sel!(onScreenParametersChange:),
            name: ns_string("NSApplicationDidChangeScreenParametersNotification"),
            object: ptr::null_mut::<AnyObject>()
        ];
        let platform = get_mac_platform(this);
        let callback = {
            let mut state = platform.0.lock();
            if (state.on_system_sleep.is_some() || state.on_system_wake.is_some())
                && !state.system_power_observers_registered
            {
                register_system_power_observers(this);
                state.system_power_observers_registered = true;
            }
            state.finish_launching.take()
        };
        if let Some(callback) = callback {
            callback();
        }
    }
}

/// `observer` must be the app delegate, whose class declares `onSystemSleep:`
/// and `onSystemWake:` (see `build_classes`).
fn register_system_power_observers(observer: &AnyObject) {
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    // SAFETY: both selectors are declared on the delegate class with the
    // notification-handler signature these observers are invoked with.
    unsafe {
        center.addObserver_selector_name_object(
            observer,
            objc2::sel!(onSystemSleep:),
            Some(NSWorkspaceWillSleepNotification),
            None,
        );
        center.addObserver_selector_name_object(
            observer,
            objc2::sel!(onSystemWake:),
            Some(NSWorkspaceDidWakeNotification),
            None,
        );
    }
}

extern "C-unwind" fn should_handle_reopen(
    this: &AnyObject,
    _: Sel,
    _: *mut AnyObject,
    has_open_windows: Bool,
) -> Bool {
    if !has_open_windows.as_bool() {
        let platform = unsafe { get_mac_platform(this) };
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.reopen.take() {
            drop(lock);
            callback();
            platform.0.lock().reopen.get_or_insert(callback);
        }
    }
    Bool::YES
}

extern "C-unwind" fn will_terminate(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let platform = unsafe { get_mac_platform(this) };
    let mut lock = platform.0.lock();
    if let Some(mut callback) = lock.quit.take() {
        drop(lock);
        callback();
        platform.0.lock().quit.get_or_insert(callback);
    }
}

extern "C-unwind" fn on_keyboard_layout_change(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let platform = unsafe { get_mac_platform(this) };
    let mut lock = platform.0.lock();
    lock.keyboard_mapper = Rc::default();
    if let Some(mut callback) = lock.on_keyboard_layout_change.take() {
        drop(lock);
        callback();
        platform
            .0
            .lock()
            .on_keyboard_layout_change
            .get_or_insert(callback);
    }
}

extern "C-unwind" fn on_screen_parameters_change(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    // Defer to the next run loop iteration to avoid re-entrant borrows of the App RefCell,
    // as NSNotificationCenter delivers this notification synchronously and it may fire while
    // the App is already borrowed (same pattern as quit() above).
    let platform = unsafe { get_mac_platform(this) };
    let platform_ptr = platform as *const MacPlatform as *mut c_void;
    unsafe {
        DispatchQueue::main().exec_async_f(platform_ptr, on_screen_parameters_change);
    }

    extern "C" fn on_screen_parameters_change(context: *mut c_void) {
        let platform = unsafe { &*(context as *const MacPlatform) };
        MacWindow::refresh_hdr_windows(platform.1);
        let callback = platform.0.lock().on_displays_changed.take();
        if let Some(mut callback) = callback {
            callback();
            platform
                .0
                .lock()
                .on_displays_changed
                .get_or_insert(callback);
        }
    }
}

// Deferred to the main queue like the wake and thermal notifications. The
// machine keeps running the main run loop for well over a frame after the
// observers return, so the block runs before it suspends.
extern "C-unwind" fn on_system_sleep(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    // SAFETY: this is the registered app delegate carrying MAC_PLATFORM_IVAR.
    let platform = unsafe { get_mac_platform(this) };
    let platform_ptr = platform as *const MacPlatform as *mut c_void;
    // SAFETY: platform lives for the process lifetime while callbacks are registered.
    unsafe {
        DispatchQueue::main().exec_async_f(platform_ptr, on_system_sleep);
    }

    extern "C" fn on_system_sleep(context: *mut c_void) {
        // SAFETY: context is the MacPlatform pointer queued above.
        let platform = unsafe { &*(context as *const MacPlatform) };
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.on_system_sleep.take() {
            drop(lock);
            callback();
            platform.0.lock().on_system_sleep.get_or_insert(callback);
        }
    }
}

extern "C-unwind" fn on_system_wake(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    // SAFETY: this is the registered app delegate carrying MAC_PLATFORM_IVAR.
    let platform = unsafe { get_mac_platform(this) };
    let platform_ptr = platform as *const MacPlatform as *mut c_void;
    // SAFETY: platform lives for the process lifetime while callbacks are registered.
    unsafe {
        DispatchQueue::main().exec_async_f(platform_ptr, on_system_wake);
    }

    extern "C" fn on_system_wake(context: *mut c_void) {
        // SAFETY: context is the MacPlatform pointer queued above.
        let platform = unsafe { &*(context as *const MacPlatform) };
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.on_system_wake.take() {
            drop(lock);
            callback();
            platform.0.lock().on_system_wake.get_or_insert(callback);
        }
    }
}

extern "C-unwind" fn open_urls(this: &AnyObject, _: Sel, _: *mut AnyObject, urls: *mut AnyObject) {
    let urls = unsafe {
        urls.cast::<NSArray<NSURL>>()
            .as_ref()
            .into_iter()
            .flat_map(|urls| urls.iter())
            .filter_map(|url| Some(url.absoluteString()?.to_string()))
            .collect::<Vec<_>>()
    };
    let platform = unsafe { get_mac_platform(this) };
    let mut lock = platform.0.lock();
    if let Some(mut callback) = lock.open_urls.take() {
        drop(lock);
        callback(urls);
        platform.0.lock().open_urls.get_or_insert(callback);
    }
}

unsafe fn menu_item_tag(item: *mut AnyObject) -> Option<NSInteger> {
    unsafe { item.as_ref() }?
        .downcast_ref::<NSMenuItem>()
        .map(NSMenuItem::tag)
}

extern "C-unwind" fn handle_menu_item(this: &AnyObject, _: Sel, item: *mut AnyObject) {
    unsafe {
        let Some(tag) = menu_item_tag(item) else {
            return;
        };
        let platform = get_mac_platform(this);
        let mut lock = platform.0.lock();
        if let Some(action) = lock.menu_action(tag).map(|item| item.action.boxed_clone())
            && let Some(mut callback) = lock.menu_command.take()
        {
            drop(lock);
            callback(action.as_ref());
            platform.0.lock().menu_command.get_or_insert(callback);
        }
    }
}

extern "C-unwind" fn validate_menu_item(this: &AnyObject, _: Sel, item: *mut AnyObject) -> Bool {
    unsafe {
        let Some(tag) = menu_item_tag(item) else {
            return Bool::NO;
        };
        let platform = get_mac_platform(this);
        let mut lock = platform.0.lock();
        let Some(item) = lock.menu_action(tag) else {
            return Bool::NO;
        };
        if item.gpui_handles_key && MENU_KEY_LOOKUP.get() {
            return Bool::NO;
        }
        let action = item.action.boxed_clone();
        let Some(mut callback) = lock.validate_menu_command.take() else {
            return Bool::NO;
        };
        drop(lock);
        let enabled = callback(action.as_ref());
        platform
            .0
            .lock()
            .validate_menu_command
            .get_or_insert(callback);
        enabled.to_objc()
    }
}

extern "C-unwind" fn menu_will_open(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        let platform = get_mac_platform(this);
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.will_open_menu.take() {
            drop(lock);
            callback();
            platform.0.lock().will_open_menu.get_or_insert(callback);
        }
    }
}

extern "C-unwind" fn menu_needs_update(this: &AnyObject, _: Sel, native: *mut AnyObject) {
    let platform = unsafe { get_mac_platform(this) };
    let windows_menu = platform.0.lock().windows_menu.clone();
    if let Some(menu) = windows_menu
        && Retained::as_ptr(&menu.native).cast::<AnyObject>() == native
    {
        menu.order_first_group();
    }
}

extern "C-unwind" fn handle_dock_menu(
    this: &AnyObject,
    _: Sel,
    _: *mut AnyObject,
) -> *mut AnyObject {
    unsafe {
        let platform = get_mac_platform(this);
        let state = platform.0.lock();
        state.dock_menu.as_ref().map_or(ptr::null_mut(), |menu| {
            Retained::as_ptr(menu).cast_mut().cast::<AnyObject>()
        })
    }
}

unsafe fn ns_url_to_path(url: *mut AnyObject) -> Result<PathBuf> {
    let path: *const c_char = unsafe { msg_send![url, fileSystemRepresentation] };
    anyhow::ensure!(!path.is_null(), "url is not a file path: {}", unsafe {
        let string: *mut NSString = msg_send![url, absoluteString];
        let string = string.as_ref().map_or(c"".as_ptr(), NSString::UTF8String);
        let string = if string.is_null() {
            c""
        } else {
            CStr::from_ptr(string)
        };
        string.to_string_lossy()
    });
    Ok(PathBuf::from(OsStr::from_bytes(unsafe {
        CStr::from_ptr(path).to_bytes()
    })))
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    pub(super) fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut AnyObject;
    pub(super) fn TISCopyCurrentKeyboardInputSource() -> *mut AnyObject;
    pub(super) fn TISGetInputSourceProperty(
        inputSource: *mut AnyObject,
        propertyKey: *const c_void,
    ) -> *mut AnyObject;

    pub(super) fn UCKeyTranslate(
        keyLayoutPtr: *const ::std::os::raw::c_void,
        virtualKeyCode: u16,
        keyAction: u16,
        modifierKeyState: u32,
        keyboardType: u32,
        keyTranslateOptions: u32,
        deadKeyState: *mut u32,
        maxStringLength: usize,
        actualStringLength: *mut usize,
        unicodeString: *mut u16,
    ) -> u32;
    pub(super) fn LMGetKbdType() -> u16;
    pub(super) static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    pub(super) static kTISPropertyInputSourceID: CFStringRef;
    pub(super) static kTISPropertyLocalizedName: CFStringRef;
    pub(super) static kTISPropertyInputSourceIsASCIICapable: CFStringRef;
    pub(super) static kTISPropertyInputSourceType: CFStringRef;
    pub(super) static kTISTypeKeyboardInputMode: CFStringRef;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn ready_renderer_completes_launch_inline(cx: &mut gpui::TestAppContext) {
        let launched = Rc::new(Cell::new(false));
        let done = launched.clone();
        launch_when_ready(
            Task::ready(Err(anyhow!("device unavailable"))),
            &cx.foreground_executor,
            move |result| {
                assert_eq!(result.err().unwrap().to_string(), "device unavailable");
                done.set(true);
            },
        );
        assert!(launched.get());
    }

    #[gpui::test]
    fn pending_renderer_finishes_the_same_launch_without_blocking(cx: &mut gpui::TestAppContext) {
        let (sender, receiver) = oneshot::channel();
        let task = cx.background_executor.spawn(async move {
            receiver.await.unwrap();
            Err(anyhow!("pipeline unavailable"))
        });
        let launched = Rc::new(Cell::new(false));
        let done = launched.clone();
        launch_when_ready(task, &cx.foreground_executor, move |result| {
            assert_eq!(result.err().unwrap().to_string(), "pipeline unavailable");
            done.set(true);
        });
        cx.run_until_parked();
        assert!(!launched.get());
        sender.send(()).unwrap();
        cx.run_until_parked();
        assert!(launched.get());
    }
}
