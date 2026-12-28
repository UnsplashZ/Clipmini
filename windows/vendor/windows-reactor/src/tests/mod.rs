use super::*;

#[track_caller]
pub(crate) fn assert_panics(expected: &str, f: impl FnOnce()) {
    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_err();
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap();
    assert!(
        message.contains(expected),
        "panic {message:?} does not contain {expected:?}"
    );
}

#[test]
fn synchronous_input_contracts_accept_new_and_legacy_declarations() {
    let views: [View; 4] = [
        Button::new().on_focus_changed_sync(|_| {}).into(),
        ListView::new()
            .on_vertical_offset_changed_sync(|| {})
            .on_viewport(Callback::new(|_| {}))
            .into(),
        Border::new()
            .on_pointer_canceled(|| {})
            .on_pointer_capture_lost(Callback::new(|_| {}))
            .into(),
        Border::new()
            .on_pointer_wheel_changed(RoutedCallback::new(|e: PointerWheelEventInfo| {
                e.horizontal && e.delta == -1
            }))
            .on_pointer_canceled_info(RoutedCallback::new(|e: PointerEventInfo| e.pointer_id == 7))
            .on_pointer_capture_lost_info(|_: PointerEventInfo| {})
            .into(),
    ];
    for View(node) in views {
        let DeclaredNode::Object(declaration) = node else {
            unreachable!()
        };
        assert_eq!(DeclarationValidator::default().validate(&declaration), 1);
    }
}

#[test]
fn pointer_capture_and_focus_remain_available_on_the_wheel_surface() {
    let properties = property_contracts(ObjectType::Border);
    for id in [PropertyId::CapturePointerOnPress, PropertyId::IsTabStop] {
        assert!(properties.contains(&PropertyContract {
            id,
            value: ValueType::Bool
        }));
    }
}

#[test]
fn cancellation_preserves_pointer_identity_and_legacy_delivery() {
    let canceled = Rc::new(Cell::new(false));
    let mark = Rc::clone(&canceled);
    let border = Border::new()
        .on_pointer_capture_lost(move || mark.set(true))
        .on_pointer_canceled_info(RoutedCallback::new(|e: PointerEventInfo| e.pointer_id == 7));
    let View(DeclaredNode::Object(node)) = border.into() else {
        unreachable!()
    };
    let info = PointerEventInfo {
        pointer_id: 7,
        ..Default::default()
    };
    for event in node.events.iter() {
        let EventValue::PointerEventInfo(handler) = &event.value else {
            unreachable!()
        };
        match handler {
            PointerCallback::Queued(callback) => callback.call(info),
            PointerCallback::Routed(callback) => {
                assert!(callback.call(info));
                assert!(!callback.call(PointerEventInfo {
                    pointer_id: 8,
                    ..info
                }));
            }
        }
    }
    assert!(canceled.get());
}
