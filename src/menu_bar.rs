//! Native macOS menu-bar controls.
use crossbeam_channel::Sender;
use objc2::{define_class, msg_send, rc::Retained, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength};
use objc2_foundation::{NSObject, NSString};

#[derive(Clone, Copy)]
pub enum Action {
    Scene(usize),
    Record,
    Broadcast,
    Standby,
    Microphone,
    ScreenAudio,
    Camera,
    CameraOverlay,
    Restore,
    Settings,
    Quit,
}

struct HandlerState {
    events: Sender<Action>,
    ctx: egui::Context,
    actions: std::cell::RefCell<Vec<Action>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "StudioRecordMenuHandler"]
    #[ivars = HandlerState]
    struct Handler;

    impl Handler {
        #[unsafe(method(studioRecordMenuAction:))]
        fn menu_action(&self, item: &NSMenuItem) {
            if let Some(action) = self.ivars().actions.borrow().get(item.tag() as usize) {
                let _ = self.ivars().events.send(*action);
                self.ivars().ctx.request_repaint();
            }
        }
    }
);

pub struct MenuBar {
    status: Retained<NSStatusItem>,
    handler: Retained<Handler>,
    rows: Vec<(String, Option<Action>)>,
}

impl MenuBar {
    pub fn new(marker: MainThreadMarker, ctx: egui::Context, events: Sender<Action>) -> Self {
        let handler = Handler::alloc(marker).set_ivars(HandlerState { events, ctx, actions: Default::default() });
        let handler = unsafe { msg_send![super(handler), init] };
        let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = status.button(marker) {
            button.setTitle(&NSString::from_str("◉"));
            button.setToolTip(Some(&NSString::from_str("Studio Record")));
        }
        Self { status, handler, rows: Vec::new() }
    }

    pub fn update(&mut self, marker: MainThreadMarker, rows: Vec<(String, Option<Action>)>) {
        if self.rows.iter().map(|row| &row.0).eq(rows.iter().map(|row| &row.0)) {
            return;
        }
        let menu = NSMenu::new(marker);
        menu.setAutoenablesItems(false);
        let mut actions = self.handler.ivars().actions.borrow_mut();
        actions.clear();
        for (title, action) in &rows {
            if title.is_empty() {
                menu.addItem(&NSMenuItem::separatorItem(marker));
                continue;
            }
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(marker), &NSString::from_str(title),
                    action.map(|_| sel!(studioRecordMenuAction:)), &NSString::from_str(""),
                )
            };
            if let Some(action) = action {
                item.setTag(actions.len() as isize);
                unsafe { item.setTarget(Some(&self.handler)) };
                actions.push(*action);
            } else {
                item.setEnabled(false);
            }
            menu.addItem(&item);
        }
        self.status.setMenu(Some(&menu));
        self.rows = rows;
    }
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.status);
    }
}
