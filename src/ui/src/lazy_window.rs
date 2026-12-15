//! Child windows built on first use.
//!
//! Settings, About, Preview and QR are created by their open handler instead of
//! at startup, so a session that never opens one never pays for its scene graph.

use std::cell::RefCell;
use std::rc::Rc;

/// UI-thread only holder for a lazily created window.
pub struct LazyWindow<W> {
    slot: Rc<RefCell<Option<Rc<W>>>>,
}

impl<W> Clone for LazyWindow<W> {
    fn clone(&self) -> Self {
        Self {
            slot: self.slot.clone(),
        }
    }
}

impl<W> LazyWindow<W> {
    pub fn new() -> Self {
        Self {
            slot: Rc::new(RefCell::new(None)),
        }
    }

    /// The window when it has already been created.
    pub fn get(&self) -> Option<Rc<W>> {
        self.slot.borrow().clone()
    }

    /// Create the window on first use; later calls return the existing one.
    pub fn get_or_create(&self, make: impl FnOnce() -> W) -> Rc<W> {
        if let Some(window) = self.get() {
            return window;
        }
        let window = Rc::new(make());
        *self.slot.borrow_mut() = Some(window.clone());
        window
    }
}

#[cfg(test)]
mod tests {
    use super::LazyWindow;
    use std::rc::Rc;

    #[test]
    fn get_or_create_reuses_the_same_window() {
        let slot = LazyWindow::<u32>::new();
        assert!(slot.get().is_none());
        let first = slot.get_or_create(|| 7);
        assert_eq!(*first, 7);
        let second = slot.get_or_create(|| 99);
        assert!(Rc::ptr_eq(&first, &second));
        assert!(Rc::ptr_eq(&slot.get().expect("window exists"), &first));
    }
}
