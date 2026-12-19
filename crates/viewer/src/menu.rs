//! The View menu in the Mac's menu bar (docs/guide/viewer.md#zoom): Actual Size (⌘0), Zoom In (⌘=), Zoom Out (⌘-) and
//! one item per zoom level, the current one checked. It is added beside the menus winit makes; a chosen item calls back
//! with its tag: a zoom level in percent, or [`ZOOM_IN`] or [`ZOOM_OUT`].
use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{ClassType, DeclaredClass, declare_class, msg_send_id, mutability, sel};
use objc2_app_kit::{NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSMenu, NSMenuItem};
use objc2_foundation::{MainThreadMarker, NSString};

pub const ZOOM_IN: isize = -1;
pub const ZOOM_OUT: isize = -2;

pub struct Ivars {
    chosen: Box<dyn Fn(isize)>,
}

declare_class!(
    struct Target;

    unsafe impl ClassType for Target {
        type Super = NSObject;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "NatemuViewerMenuTarget";
    }

    impl DeclaredClass for Target {
        type Ivars = Ivars;
    }

    unsafe impl Target {
        #[method(zoom:)]
        fn zoom(&self, sender: &NSMenuItem) {
            (self.ivars().chosen)(unsafe { sender.tag() });
        }
    }
);

/// The menu's items that show the current level; the target the items call (an item does not keep its target).
pub struct ViewMenu {
    _target: Retained<Target>,
    levels: Vec<(u32, Retained<NSMenuItem>)>,
}

impl ViewMenu {
    /// Adds the View menu to the menu bar (once winit has made it), with `levels` (percent) to choose from.
    pub fn install(mtm: MainThreadMarker, levels: &[u32], chosen: impl Fn(isize) + 'static) -> ViewMenu {
        let target: Retained<Target> = {
            let this = mtm.alloc().set_ivars(Ivars { chosen: Box::new(chosen) });
            unsafe { msg_send_id![super(this), init] }
        };
        let menu = unsafe { NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("View")) };
        let item = |title: &str, key: &str, tag: isize| {
            let i = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &NSString::from_str(title), Some(sel!(zoom:)), &NSString::from_str(key))
            };
            unsafe {
                i.setTarget(Some(&target));
                i.setTag(tag);
            }
            menu.addItem(&i);
            i
        };
        item("Actual Size", "0", 100);
        item("Zoom In", "=", ZOOM_IN);
        item("Zoom Out", "-", ZOOM_OUT);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let levels = levels.iter().map(|&l| (l, item(&format!("{l}%"), "", l as isize))).collect();
        let top = NSMenuItem::new(mtm);
        top.setSubmenu(Some(&menu));
        match unsafe { NSApplication::sharedApplication(mtm).mainMenu() } {
            Some(bar) => bar.addItem(&top),
            None => eprintln!("natemu-viewer: no menu bar, so no View menu; only --zoom sets the zoom"),
        }
        ViewMenu { _target: target, levels }
    }

    /// Checks the item of `zoom` (none when it is not one of the levels).
    pub fn show(&self, zoom: u32) {
        for (level, item) in &self.levels {
            unsafe { item.setState(if *level == zoom { NSControlStateValueOn } else { NSControlStateValueOff }) };
        }
    }
}
