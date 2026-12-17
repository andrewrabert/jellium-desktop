use parking_lot::Mutex;
use std::ffi::c_int;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSObject, NSPoint, NSString};

use jfn_platform_abi::{MenuItemId, MenuOutcome, MenuSelection};

use crate::dispatch::post_to_main;
use crate::init::PlayerWindow;

pub(crate) enum MenuEntry {
    Separator,
    Command {
        id: MenuItemId,
        title: String,
        enabled: bool,
        checked: bool,
    },
}

pub(crate) struct MenuSpec {
    pub entries: Vec<MenuEntry>,
    pub x: c_int,
    pub y: c_int,
    pub positioned_on: Option<MenuItemId>,
    pub min_width: Option<c_int>,
}

struct SelectionCb {
    fired: Mutex<Option<MenuSelection>>,
}

impl SelectionCb {
    fn fire(&self, outcome: MenuOutcome) {
        let cb = self.fired.lock().take();
        if let Some(cb) = cb {
            cb.resolve(outcome);
        }
    }
}

struct TargetIvars {
    cb: Arc<SelectionCb>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JfnMenuTarget"]
    #[ivars = TargetIvars]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(itemPicked:))]
        fn item_picked(&self, item: &AnyObject) {
            let tag: isize = unsafe { msg_send![item, tag] };
            self.ivars()
                .cb
                .fire(MenuOutcome::Chosen(MenuItemId::new(tag as c_int)));
        }
    }
);

/// Owns what the menu needs so it outlives the caller across the async hop to
/// the main queue.
struct MenuRun {
    window: Arc<PlayerWindow>,
    cb: Arc<SelectionCb>,
    spec: MenuSpec,
}

unsafe fn show_menu_on_main(run: MenuRun) {
    let (Some(_), Some(input_view)) = (run.window.ns_window(), run.window.input_view()) else {
        // Report cancel so callers don't hang waiting on a selection.
        run.cb.fire(MenuOutcome::Dismissed);
        return;
    };

    let menu_cls = objc2::class!(NSMenu);
    let menu: *mut AnyObject = unsafe { msg_send![menu_cls, alloc] };
    let empty = NSString::from_str("");
    let menu: *mut AnyObject = unsafe { msg_send![menu, initWithTitle: &*empty] };
    let _: () = unsafe { msg_send![menu, setAutoenablesItems: false] };

    let ivars = TargetIvars { cb: run.cb.clone() };
    let target = MenuTarget::alloc().set_ivars(ivars);
    let target: Retained<MenuTarget> = unsafe { msg_send![super(target), init] };

    let item_picked_sel = objc2::sel!(itemPicked:);
    let item_cls = objc2::class!(NSMenuItem);
    let key_equiv = NSString::from_str("");

    let mut positioning_item: *mut AnyObject = std::ptr::null_mut();
    for entry in &run.spec.entries {
        let MenuEntry::Command {
            id,
            title,
            enabled,
            checked,
        } = entry
        else {
            let sep: *mut AnyObject = unsafe { msg_send![item_cls, separatorItem] };
            let _: () = unsafe { msg_send![menu, addItem: sep] };
            continue;
        };
        let title = NSString::from_str(title);
        let item: *mut AnyObject = unsafe { msg_send![item_cls, alloc] };
        let item: *mut AnyObject = unsafe {
            msg_send![
                item,
                initWithTitle: &*title,
                action: item_picked_sel,
                keyEquivalent: &*key_equiv,
            ]
        };
        let _: () = unsafe { msg_send![item, setTag: id.get() as isize] };
        let _: () = unsafe { msg_send![item, setTarget: &*target] };
        let _: () = unsafe { msg_send![item, setEnabled: *enabled] };
        if *checked {
            // NSControlStateValueOn == 1
            let _: () = unsafe { msg_send![item, setState: 1isize] };
        }
        let _: () = unsafe { msg_send![menu, addItem: item] };
        if run.spec.positioned_on == Some(*id) {
            positioning_item = item;
        }
    }

    if let Some(w) = run.spec.min_width {
        let _: () = unsafe { msg_send![menu, setMinimumWidth: w as f64] };
    }

    let location = NSPoint {
        x: run.spec.x as f64,
        y: run.spec.y as f64,
    };
    let _: bool = unsafe {
        msg_send![
            menu,
            popUpMenuPositioningItem: positioning_item,
            atLocation: location,
            inView: &*input_view,
        ]
    };

    // Modal call; if no item was picked the target hasn't fired yet —
    // report cancel.
    run.cb.fire(MenuOutcome::Dismissed);
    drop(target);
}

pub(crate) fn present_on_main(
    window: Arc<PlayerWindow>,
    spec: MenuSpec,
    on_selected: Option<MenuSelection>,
) {
    let cb = Arc::new(SelectionCb {
        fired: Mutex::new(on_selected),
    });
    post_to_main(move || unsafe { show_menu_on_main(MenuRun { window, cb, spec }) });
}
