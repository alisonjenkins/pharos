//! Loading something once per screen, however late the connection comes: a
//! settings page opened offline has no API at mount, and gets one when the
//! server is back while the page is still on screen.

use std::future::Future;

use dioxus::prelude::*;

/// Runs `load` with the value of `source` as soon as it has one, and again on
/// each new value until a load answers `true`. After that it never runs again
/// for this component.
pub fn use_load_once<T, F>(source: Signal<Option<T>>, load: impl Fn(T) -> F + 'static)
where
    T: Clone + 'static,
    F: Future<Output = bool> + 'static,
{
    let mut done = use_signal(|| false);
    use_effect(move || {
        let Some(value) = source.read().clone() else {
            return;
        };
        if *done.peek() {
            return;
        }
        let loading = load(value);
        spawn(async move {
            if loading.await {
                done.set(true);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use futures_util::FutureExt as _;

    use super::*;

    #[derive(Clone, Default)]
    struct Seen {
        loads: Rc<RefCell<Vec<u32>>>,
        source: Rc<Cell<Option<Signal<Option<u32>>>>>,
    }

    /// Loads that answer `false` for 1 (a failure), `true` for the rest.
    fn screen(seen: Seen) -> Element {
        let source = use_signal(|| None::<u32>);
        seen.source.set(Some(source));
        let loads = Rc::clone(&seen.loads);
        use_load_once(source, move |v| {
            loads.borrow_mut().push(v);
            async move { v != 1 }
        });
        rsx! {}
    }

    fn settle(dom: &mut VirtualDom) {
        for _ in 0..5 {
            let _ = dom.wait_for_work().now_or_never();
            dom.render_immediate(&mut dioxus::core::NoOpMutations);
        }
    }

    /// A page opened offline loads when the connection comes, a failed load
    /// is tried again on the next one, and a loaded page asks no more.
    #[test]
    fn it_loads_when_the_source_arrives_and_only_until_it_worked() {
        let seen = Seen::default();
        let mut dom = VirtualDom::new_with_props(screen, seen.clone());
        dom.rebuild_in_place();
        settle(&mut dom);
        assert!(seen.loads.borrow().is_empty(), "nothing to load from yet");
        let Some(mut source) = seen.source.get() else {
            panic!("the screen never mounted");
        };
        for (value, want) in [
            (Some(1), vec![1]),
            (None, vec![1]),
            (Some(2), vec![1, 2]),
            (Some(3), vec![1, 2]),
        ] {
            dom.in_runtime(|| source.set(value));
            settle(&mut dom);
            assert_eq!(*seen.loads.borrow(), want, "after {value:?}");
        }
    }
}
