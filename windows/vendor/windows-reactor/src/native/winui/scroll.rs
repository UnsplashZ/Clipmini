use super::*;
use native::ScrollingInteractionState as State;

/// Owned by one observation. These handlers never consume the input.
pub(super) struct ScrollInput {
    _wheel: windows_core::EventRevoker,
    _press: windows_core::EventRevoker,
    _drag: windows_core::EventRevoker,
    _key: windows_core::EventRevoker,
}

impl ScrollInput {
    pub(super) fn subscribe(
        view: &native::ScrollView,
        last: &Rc<Cell<Option<Instant>>>,
    ) -> windows_core::Result<Self> {
        let element = view.cast::<native::IUIElement>()?;
        let wheel = Rc::clone(last);
        let press = Rc::clone(last);
        let drag = Rc::clone(last);
        let key = Rc::clone(last);
        Ok(Self {
            _wheel: element.PointerWheelChanged(local::handler(move |_, _| {
                wheel.set(Some(Instant::now()));
            }))?,
            _press: element.PointerPressed(local::handler(move |_, _| {
                press.set(Some(Instant::now()));
            }))?,
            _drag: element.PointerMoved(local::handler(
                move |_, args: Ref<native::PointerRoutedEventArgs>| {
                    if let Some(args) = args.as_ref()
                        && args
                            .Pointer()
                            .and_then(|p| p.IsInContact())
                            .unwrap_or(false)
                    {
                        drag.set(Some(Instant::now()));
                    }
                },
            ))?,
            _key: element.PreviewKeyDown(local::handler(
                move |_, args: Ref<native::KeyRoutedEventArgs>| {
                    if let Some(args) = args.as_ref()
                        && args.Key().is_ok_and(is_scroll_key)
                    {
                        key.set(Some(Instant::now()));
                    }
                },
            ))?,
        })
    }
}

fn is_scroll_key(key: native::VirtualKey) -> bool {
    use native::VirtualKey as Key;
    matches!(
        key,
        Key::Space
            | Key::PageUp
            | Key::PageDown
            | Key::End
            | Key::Home
            | Key::Left
            | Key::Up
            | Key::Right
            | Key::Down
    )
}

pub(super) struct ScrollRequests {
    pub(super) _completed: windows_core::EventRevoker,
    pub(super) tracking: ScrollTracking,
}

#[derive(Default)]
pub(super) struct ScrollTracking {
    pub(super) pending: HashMap<i32, PendingScroll>,
    pub(super) issued: Option<Instant>,
    pub(super) issuing: bool,
}

pub(super) struct PendingScroll {
    pub(super) target: (f64, f64),
    pub(super) completion: Callback<Result<ScrollViewMetrics, IntegrationError>>,
}

impl ScrollRequests {
    pub(super) fn cancel(self) {
        for request in self.tracking.pending.into_values() {
            request.completion.call(Err(IntegrationError::Unavailable));
        }
    }
}

pub(super) fn scroll_view_metrics(
    view: &native::ScrollView,
) -> windows_core::Result<ScrollViewMetrics> {
    Ok(ScrollViewMetrics {
        user_initiated: false,
        horizontal_offset: view.HorizontalOffset()?,
        vertical_offset: view.VerticalOffset()?,
        viewport_width: view.ViewportWidth()?,
        viewport_height: view.ViewportHeight()?,
        extent_width: view.ExtentWidth()?,
        extent_height: view.ExtentHeight()?,
    })
}

/// The origin belongs to a single offset change. Layout snapshots and
/// completion callbacks always keep the default (false) value.
pub(super) fn user_scrolled(
    old: ScrollViewMetrics,
    new: ScrollViewMetrics,
    state: State,
    input: Option<Instant>,
    requests: Option<&ScrollTracking>,
) -> bool {
    if requests.is_some_and(|r| r.issuing)
        || (old.horizontal_offset == new.horizontal_offset
            && old.vertical_offset == new.vertical_offset)
    {
        return false;
    }
    // Keyboard and scrollbar input can move an Idle or animating view. Expire
    // unused input (e.g. a wheel tick at the end) and supersede it on ScrollTo.
    if !matches!(state, State::Interaction | State::Inertia) {
        let direct = input.is_some_and(|at| {
            requests
                .and_then(|r| r.issued)
                .is_none_or(|start| at > start)
                && at.elapsed() <= Duration::from_millis(300)
        });
        if !direct
            || !matches!(state, State::Idle | State::Animation)
            || old.extent_width != new.extent_width
            || old.extent_height != new.extent_height
            || old.viewport_width != new.viewport_width
            || old.viewport_height != new.viewport_height
        {
            return false;
        }
    }
    !requests.is_some_and(|r| r.pending.values().any(|p| at_target(new, p.target)))
}

fn at_target(view: ScrollViewMetrics, (x, y): (f64, f64)) -> bool {
    // WinUI clamps to the current extent and the compositor uses float offsets.
    let reached = |actual: f64, target: f64, extent: f64, viewport: f64| {
        let clamped = target.clamp(0.0, (extent - viewport).max(0.0));
        actual as f32 == clamped as f32
    };
    reached(
        view.horizontal_offset,
        x,
        view.extent_width,
        view.viewport_width,
    ) && reached(
        view.vertical_offset,
        y,
        view.extent_height,
        view.viewport_height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(x: f64, y: f64) -> ScrollViewMetrics {
        ScrollViewMetrics {
            horizontal_offset: x,
            vertical_offset: y,
            viewport_width: 100.0,
            viewport_height: 80.0,
            extent_width: 500.0,
            extent_height: 600.0,
            user_initiated: false,
        }
    }

    #[test]
    fn offsets_require_native_motion_or_recent_scroll_input() {
        let old = view(0.0, 0.0);
        let moved = view(0.25, 0.0);
        let now = Instant::now();
        for state in [State::Interaction, State::Inertia] {
            assert!(user_scrolled(old, moved, state, None, None));
            assert!(!user_scrolled(old, old, state, Some(now), None));
        }
        for state in [State::Idle, State::Animation] {
            assert!(!user_scrolled(old, moved, state, None, None));
            assert!(user_scrolled(old, moved, state, Some(now), None));
            assert!(!user_scrolled(
                old,
                moved,
                state,
                Some(now - Duration::from_secs(1)),
                None
            ));
            let resized = ScrollViewMetrics {
                extent_height: 100.0,
                ..moved
            };
            assert!(!user_scrolled(old, resized, state, Some(now), None));
        }
        assert!(is_scroll_key(native::VirtualKey::PageDown));
        assert!(is_scroll_key(native::VirtualKey::Left));
        assert!(!is_scroll_key(native::VirtualKey::Tab));
        assert!(!is_scroll_key(native::VirtualKey::C));
    }

    #[test]
    fn scroll_requests_exclude_clamped_targets_but_allow_user_interruptions() {
        let old = view(0.0, 0.0);
        let now = Instant::now();
        let mut requests = ScrollTracking {
            issued: Some(now - Duration::from_millis(5)),
            ..Default::default()
        };
        for (id, target) in [(1, (35.0, 40.0)), (2, (999.0, -10.0))] {
            requests.pending.insert(
                id,
                PendingScroll {
                    target,
                    completion: Callback::new(|_| {}),
                },
            );
        }
        let changed =
            |new, state, input| user_scrolled(old, new, state, Some(input), Some(&requests));
        assert!(!changed(view(35.0, 40.0), State::Inertia, now));
        assert!(!changed(view(400.0, 0.0), State::Idle, now));
        assert!(!changed(
            view(10.0, 10.0),
            State::Animation,
            now - Duration::from_millis(10)
        ));
        assert!(changed(view(35.0, 40.25), State::Interaction, now));
        assert!(changed(view(0.0, 20.0), State::Idle, now));
        requests.pending.remove(&1);
        assert!(user_scrolled(
            old,
            view(35.0, 40.0),
            State::Inertia,
            None,
            Some(&requests)
        ));
        requests.issuing = true;
        assert!(!user_scrolled(
            old,
            view(10.0, 40.0),
            State::Inertia,
            None,
            Some(&requests)
        ));
    }
}
