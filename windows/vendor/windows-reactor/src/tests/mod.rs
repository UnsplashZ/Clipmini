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

#[test]
fn element_ref_prunes_dead_observations_on_observe_and_drop() {
    let image = ElementRef::<Image>::new();
    let obs1 = image.observe_rasterization_scale(|_| {});
    let obs2 = image.observe_rasterization_scale(|_| {});
    let obs3 = image.observe_rasterization_scale(|_| {});
    assert_eq!(image.observation_count(), 3);

    drop(obs1);
    assert_eq!(
        image.observation_count(),
        2,
        "ElementObservation::drop must prune dropped entries"
    );

    // Dropping obs2 and observing again must keep the vec bounded.
    drop(obs2);
    let obs4 = image.observe_rasterization_scale(|_| {});
    assert_eq!(
        image.observation_count(),
        2,
        "ElementRef::observe must prune dead entries before pushing"
    );
    drop((obs3, obs4));
    assert_eq!(image.observation_count(), 0);
}

fn test_runtime() -> Runtime {
    Runtime::new(SharedWinUiAdapter::default())
}

#[test]
fn reconcile_flyout_replaces_when_kind_changes() {
    let mut runtime = test_runtime();
    let root = runtime.mount_for_test(Button::new().flyout_with(
        Flyout::rich(TextBlock::new().text("hi")).placement(FlyoutPlacement::Bottom),
    ));
    let (old_flyout, _) = runtime.graph().flyout(root).unwrap();
    assert_eq!(runtime.graph().kind(old_flyout), Some(ObjectType::TextBlock));

    let second: View = Button::new().flyout_with(
        Flyout::rich(Border::new()).placement(FlyoutPlacement::Bottom),
    );
    let batch = runtime.plan_subtree_update(root, second);
    let (new_flyout, _) = runtime.graph().flyout(root).unwrap();
    assert_eq!(runtime.graph().kind(new_flyout), Some(ObjectType::Border));
    assert_ne!(old_flyout, new_flyout);
    assert!(batch.mutations().iter().any(|m| matches!(
        m,
        Mutation::SetFlyout { target, content: None, .. } if *target == root
    )));
    assert!(batch.mutations().iter().any(|m| matches!(
        m,
        Mutation::Destroy { object } if *object == old_flyout
    )));
    assert!(batch.mutations().iter().any(|m| matches!(
        m,
        Mutation::SetFlyout { target, content: Some(content), .. }
            if *target == root && *content == new_flyout
    )));
}

#[test]
fn title_bar_move_to_earlier_sibling_succeeds_and_duplicate_panics() {
    let mut runtime = test_runtime();
    let root = runtime.mount_for_test(StackPanel::new().keyed_children([
        keyed("a", TextBlock::new().text("placeholder")),
        keyed("b", TitleBar::new().title("App")),
    ]));
    let old_bar = runtime.graph().children(root, RelationId::Children).unwrap()[1];

    // Move TitleBar from key "b" to earlier sibling key "a".
    let moved: View = StackPanel::new()
        .keyed_children([
            keyed("a", TitleBar::new().title("App")),
            keyed("b", TextBlock::new().text("placeholder")),
        ])
        .into();
    let batch = runtime.plan_subtree_update(root, moved);
    let new_bar = runtime.graph().children(root, RelationId::Children).unwrap()[0];
    assert!(batch.mutations().iter().any(|m| matches!(
        m,
        Mutation::ClearWindowTitleBar { object } if *object == old_bar
    )));
    assert!(matches!(
        batch.mutations().last(),
        Some(Mutation::SetWindowTitleBar { object, .. }) if *object == new_bar
    ));

    // Declaring two TitleBars in one tree is rejected by DeclarationValidator.
    let duplicate: View = StackPanel::new()
        .keyed_children([
            keyed("a", TitleBar::new().title("One")),
            keyed("b", TitleBar::new().title("Two")),
        ])
        .into();
    assert_panics("window title bar declared more than once", || {
        let _ = DeclarationValidator::default().validate(duplicate.0.as_object());
    });
}

#[test]
fn replace_object_on_items_repeater_emits_recycle() {
    let mut runtime = test_runtime();
    let root = runtime.mount_for_test(StackPanel::new().keyed_children([keyed(
        "list",
        ItemsRepeater::new().items([keyed("r1", TextBlock::new().text("row1"))]),
    )]));
    let repeater = runtime.graph().children(root, RelationId::Children).unwrap()[0];
    let container = RealizedContainer(7);
    let lease = runtime
        .virtual_work_for_test(RealizationRequest::Realize {
            collection: repeater,
            container,
            index: 0,
            source_revision: 0,
        })
        .unwrap();
    let VirtualWork::Realize { lease, index, .. } = lease else {
        unreachable!()
    };
    let _ = runtime.plan_realize_virtual(&lease, index, TextBlock::new().text("row1"));

    // Replace the ItemsRepeater with a TextBlock; must emit Recycle instead of Remove.
    let batch = runtime.plan_subtree_update(repeater, TextBlock::new().text("replaced"));
    assert!(batch.mutations().iter().any(|m| matches!(
        m,
        Mutation::Recycle { parent, container: c, .. } if *parent == repeater && *c == container
    )));
    assert!(!batch.mutations().iter().any(|m| matches!(
        m,
        Mutation::Remove { parent, .. } if *parent == repeater
    )));
}

#[test]
fn virtual_refreshes_deduplicates_per_container() {
    let mut runtime = test_runtime();
    let collection = ObjectId::test(1);
    let c1 = RealizedContainer(1);
    let c2 = RealizedContainer(2);
    runtime.enqueue_virtual_refreshes_for_test(vec![
        RealizationRequest::Realize {
            collection,
            container: c1,
            index: 0,
            source_revision: 0,
        },
        RealizationRequest::Realize {
            collection,
            container: c2,
            index: 1,
            source_revision: 1,
        },
        RealizationRequest::Realize {
            collection,
            container: c1,
            index: 2,
            source_revision: 2,
        },
    ]);
    let refreshes = runtime.virtual_refreshes_for_test();
    assert_eq!(refreshes.len(), 2);
    assert_eq!(
        refreshes[0],
        RealizationRequest::Realize {
            collection,
            container: c2,
            index: 1,
            source_revision: 1,
        }
    );
    assert_eq!(
        refreshes[1],
        RealizationRequest::Realize {
            collection,
            container: c1,
            index: 2,
            source_revision: 2,
        }
    );
}

#[test]
fn reconcile_keyed_many_removes_in_reverse_index_order() {
    let mut runtime = test_runtime();
    let root = runtime.mount_for_test(StackPanel::new().keyed_children([
        keyed("k0", TextBlock::new().text("0")),
        keyed("k1", TextBlock::new().text("1")),
        keyed("k2", TextBlock::new().text("2")),
        keyed("k3", TextBlock::new().text("3")),
    ]));
    let next: View = StackPanel::new()
        .keyed_children([keyed("k2", TextBlock::new().text("2"))])
        .into();
    let batch = runtime.plan_subtree_update(root, next);
    let removed_indices: Vec<usize> = batch
        .mutations()
        .iter()
        .filter_map(|m| match m {
            Mutation::Remove { index, .. } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(removed_indices, vec![3, 1, 0]);
}

#[test]
fn merge_attachments_merges_all_five_and_checks_mutual_exclusion() {
    let mut current: Option<Box<DeclaredAttachments>> = None;
    let tooltip = DeclaredTooltip {
        content: Box::new(View::from(TextBlock::new().text("tip")).0),
        placement: TooltipPlacement::Top,
    };
    let dialog = DeclaredContentDialog {
        declaration: ContentDialog::new().0,
        open: false,
    };
    let menu = DeclaredMenu {
        menu: Menu::new(vec![], Callback::new(|_: Key| {})),
    };
    let additional = Box::new(DeclaredAttachments {
        tooltip: Some(tooltip),
        flyout: None,
        menu: Some(menu),
        command_bar_flyout: None,
        content_dialog: Some(dialog),
    });
    merge_attachments(&mut current, Some(additional));
    let merged = current.as_ref().unwrap();
    assert!(merged.tooltip.is_some());
    assert!(merged.menu.is_some());
    assert!(merged.content_dialog.is_some());

    // Merging a flyout when a menu is already present must panic on mutual exclusion.
    let conflict = Box::new(DeclaredAttachments {
        flyout: Some(DeclaredFlyout {
            content: Box::new(View::from(TextBlock::new().text("f")).0),
            placement: FlyoutPlacement::Bottom,
        }),
        ..Default::default()
    });
    assert_panics("mutually exclusive", || {
        let mut c = current.clone();
        merge_attachments(&mut c, Some(conflict));
    });
}

#[test]
fn root_element_ref_binds_through_endpoint_and_enqueues() {
    let mut runtime = test_runtime();
    let root = runtime.mount_for_test(Button::new());
    let endpoint = runtime.reference_endpoint();
    let root_ref = ElementRef::<Button>::new();
    assert!(!root_ref.is_bound_to(&endpoint, root));
    root_ref.bind(endpoint.clone(), root);
    assert!(root_ref.is_bound_to(&endpoint, root));
    let queued = root_ref.request_notification_result(
        AutomationNotification {
            activity_id: Rc::from("a"),
            text: Rc::from("hello"),
            kind: AutomationNotificationKind::Other,
            processing: AutomationNotificationProcessing::MostRecent,
        },
        |_| {},
    );
    assert!(queued, "bound root ref must enqueue imperative requests");
    root_ref.set(None);
    assert!(!root_ref.is_bound_to(&endpoint, root));
}

#[test]
fn reconcile_events_skips_empty_set_events_and_validates_reused_menu_keys() {
    let mut runtime = test_runtime();
    let menu = Menu::new(
        vec![MenuItem::item("k1", "One"), MenuItem::item("k2", "Two")],
        Callback::new(|_: Key| {}),
    );
    let root = runtime.mount_for_test(Button::new().menu(menu.clone()));
    let same = runtime.plan_subtree_update(root, Button::new().menu(menu));
    assert!(
        !same
            .mutations()
            .iter()
            .any(|m| matches!(m, Mutation::SetEvents { .. }))
    );

    // Duplicate menu keys still panic when Validator reuses menu_keys.
    let bad_menu = Menu::new(
        vec![MenuItem::item("dup", "One"), MenuItem::item("dup", "Two")],
        Callback::new(|_: Key| {}),
    );
    let view: View = Button::new().menu(bad_menu);
    assert_panics("duplicate key", || {
        let _ = DeclarationValidator::default().validate(view.0.as_object());
    });
}
