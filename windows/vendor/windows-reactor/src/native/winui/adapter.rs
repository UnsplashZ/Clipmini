use super::*;

impl ComponentHost {
    pub(crate) fn set_realizer(&mut self, realizer: impl Fn() + 'static) {
        self.runtime()
            .adapter()
            .state
            .borrow_mut()
            .set_realizer(realizer);
    }
}

/// The WinUI adapter shared between a component host and the native callbacks that run while
/// the host applies a batch. A layout forced by a native call realizes virtualized rows by
/// planning and applying their batches within that call, so the adapter is borrowed per step
/// rather than for a whole batch.
#[derive(Clone, Default)]
pub(crate) struct SharedWinUiAdapter {
    state: Rc<RefCell<WinUiAdapter>>,
}

impl SharedWinUiAdapter {
    /// Returns whether a nested batch can be applied: no native call is running with the adapter
    /// borrowed.
    pub(crate) fn is_available(&self) -> bool {
        self.state.try_borrow_mut().is_ok()
    }

    pub(crate) fn create_window_with_policy(
        &self,
        root: ObjectId,
        policy: &WindowPolicy,
    ) -> Result<NativeWindow, WinUiError> {
        self.state
            .borrow_mut()
            .create_window_with_policy(root, policy)
    }

    fn apply_mutations(&self, mutations: &[Mutation]) -> Result<(), WinUiError> {
        let state = &*self.state;
        let mut initializing = HashSet::new();
        let mut live_regions = LiveRegionBatch::default();
        for mutation in mutations {
            if let Mutation::SetProperties { object, set, clear } = mutation {
                state
                    .borrow_mut()
                    .record_live_regions(&mut live_regions, *object, set, clear);
                set_properties(state, *object, set, clear, initializing.remove(object))?;
            } else {
                state
                    .borrow_mut()
                    .apply_mutation(mutation, &mut initializing)?;
            }
        }
        let state = state.borrow();
        state.raise_live_regions(live_regions)?;
        state.sync_window_title_bars()
    }
}

impl SharedWinUiAdapter {
    pub(crate) fn set_event_drain(&self, drain: UiCallback) {
        self.state.borrow_mut().set_event_drain(drain);
    }

    pub(crate) fn peek_native_event(&self) -> Option<NativeEvent> {
        self.state.borrow().peek_native_event()
    }

    pub(crate) fn peek_native_dispatch(&self) -> Option<NativeEvent> {
        self.state.borrow().peek_native_dispatch()
    }

    pub(crate) fn pop_native_event(&mut self) -> Option<NativeEvent> {
        self.state.borrow_mut().pop_native_event()
    }

    pub(crate) fn apply(&mut self, mutations: &[Mutation]) {
        let index_writes = mutations
            .iter()
            .filter_map(|mutation| match mutation {
                Mutation::SetProperties { object, set, .. } => Some((object, set)),
                _ => None,
            })
            .flat_map(|(object, set)| {
                set.iter()
                    .filter(|property| matches!(property.value, PropertyValue::SelectionIndex(_)))
                    .map(|property| (*object, property.id))
            })
            .collect();
        // A batch applied within another restores the outer batch's index writes and leaves the
        // images released by the outer batch to it.
        let outer = {
            let mut state = self.state.borrow_mut();
            state.apply_depth += 1;
            std::mem::replace(&mut state.index_writes, index_writes)
        };
        let result = self.apply_mutations(mutations);
        let mut state = self.state.borrow_mut();
        state.index_writes = outer;
        state.apply_depth -= 1;
        result.unwrap();
        if state.apply_depth == 0 {
            state.released_images.clear();
            state.images.prune(NativeImageSource::is_pending);
        }
    }

    pub(crate) fn imperative(&mut self, request: ImperativeRequest) {
        self.state.borrow_mut().apply_imperative(request).unwrap();
    }
}

impl WinUiAdapter {
    fn apply_mutation(
        &mut self,
        mutation: &Mutation,
        initializing: &mut HashSet<ObjectId>,
    ) -> Result<(), WinUiError> {
        {
            match mutation {
                Mutation::Create { object, kind } => {
                    self.create(*object, *kind)?;
                    initializing.insert(*object);
                }
                Mutation::Replace { object, kind } => {
                    self.replace(*object, *kind)?;
                    initializing.insert(*object);
                }
                Mutation::SetProperties { .. } => unreachable!(),
                Mutation::SetEvents { object, set, clear } => {
                    self.set_events(*object, set, clear)?;
                }
                Mutation::ClearWindowTitleBar { object } => {
                    self.clear_window_title_bar(*object)?;
                }
                Mutation::SetWindowTitleBar { object, height } => {
                    self.set_window_title_bar(*object, *height)?;
                }
                Mutation::SetTooltip {
                    target,
                    tooltip,
                    placement,
                } => self.set_tooltip(*target, *tooltip, *placement)?,
                Mutation::SetFlyout {
                    target,
                    content,
                    placement,
                } => self.set_flyout(*target, *content, *placement)?,
                Mutation::SetMenu {
                    target,
                    menu,
                    revision,
                } => self.set_menu(*target, menu.as_ref(), *revision)?,
                Mutation::SetCommandBarFlyout {
                    target,
                    flyout,
                    revision,
                } => self.set_command_bar_flyout(*target, flyout.as_ref(), *revision)?,
                Mutation::SetContentDialog { owner, dialog } => {
                    self.set_content_dialog(*owner, *dialog)?;
                }
                Mutation::SetContentDialogOpen { dialog, open } => {
                    self.set_content_dialog_open(*dialog, *open)?;
                }
                Mutation::SetVirtualSource {
                    object,
                    keys,
                    source_revision,
                } => {
                    if let Some(items) = self.virtual_items.get(object) {
                        items.reset(keys, *source_revision)?;
                    } else {
                        let repeater = match self.handles.get(object) {
                            Some(Handle::Generated(GeneratedHandle::ItemsRepeater(repeater))) => {
                                repeater.clone()
                            }
                            Some(_) => return Err(WinUiError::InvalidObject(*object)),
                            None => return Err(WinUiError::MissingObject(*object)),
                        };
                        let items = NativeVirtualItems::new(
                            &repeater,
                            *object,
                            keys,
                            *source_revision,
                            Rc::clone(&self.event_queue),
                        )?;
                        self.virtual_items.insert(*object, items);
                    }
                }
                Mutation::Realize {
                    parent,
                    relation,
                    container,
                    child,
                    ..
                } => {
                    let content = self.ui_element(*child)?;
                    let items = self
                        .virtual_items
                        .get(parent)
                        .ok_or(WinUiError::InvalidObject(*parent))?;
                    items.shells.set_content(*container, Some(&content))?;
                    self.owners.insert(*child, (*parent, *relation));
                }
                Mutation::Recycle {
                    parent,
                    container,
                    child,
                    ..
                } => {
                    let items = self
                        .virtual_items
                        .get(parent)
                        .ok_or(WinUiError::InvalidObject(*parent))?;
                    items.shells.set_content(*container, None)?;
                    items.shells.acknowledge_recycle(*container)?;
                    if let Some(child) = child
                        && self
                            .owners
                            .get(child)
                            .is_some_and(|(owner, _)| owner == parent)
                    {
                        self.owners.remove(child);
                    }
                }
                Mutation::Attach {
                    parent,
                    relation,
                    child,
                } => self.attach(*parent, *relation, *child)?,
                Mutation::Detach {
                    parent,
                    relation,
                    child,
                } => self.detach(*parent, *relation, *child)?,
                Mutation::Insert {
                    parent,
                    relation,
                    child,
                    index,
                } => self.insert(*parent, *relation, *child, *index)?,
                Mutation::Remove {
                    parent,
                    relation,
                    child,
                    index,
                } => self.remove(*parent, *relation, *child, *index)?,
                Mutation::Reorder {
                    parent,
                    relation,
                    moves,
                    children,
                } => self.reorder(*parent, *relation, moves, children)?,
                Mutation::Destroy { object } => {
                    if self
                        .window_title_bar
                        .is_some_and(|(current, _)| current == *object)
                    {
                        return Err(WinUiError::InvalidObject(*object));
                    }
                    if self.owners.contains_key(object) {
                        return Err(WinUiError::StillOwned(*object));
                    }
                    if self.tooltips.contains_key(object)
                        || self.tooltip_owners.contains_key(object)
                        || self.flyouts.contains_key(object)
                        || self.flyout_owners.contains_key(object)
                        || self.menus.contains_key(object)
                        || self.command_bar_flyouts.contains_key(object)
                        || self.content_dialogs.contains_key(object)
                        || self.content_dialog_owners.contains_key(object)
                    {
                        return Err(WinUiError::StillOwned(*object));
                    }
                    let handle = self
                        .handles
                        .remove(object)
                        .ok_or(WinUiError::MissingObject(*object))?;
                    self.release_object(*object, handle)?;
                }
            }
        }
        Ok(())
    }

    // A reorder whose object was destroyed resolves to nothing; peek and pop skip it alike.
    pub(crate) fn peek_native_event(&self) -> Option<NativeEvent> {
        let events = self.event_queue.events.borrow();
        events.iter().find_map(|queued| self.native_event(queued))
    }

    pub(crate) fn peek_native_dispatch(&self) -> Option<NativeEvent> {
        let events = self.event_queue.events.borrow();
        events
            .iter()
            .filter(|queued| queued.dispatches())
            .filter_map(|queued| self.native_event(queued))
            .find(NativeEvent::dispatches)
    }

    pub(crate) fn pop_native_event(&mut self) -> Option<NativeEvent> {
        loop {
            let queued = self.event_queue.events.borrow_mut().pop_front()?;
            if let Some(event) = self.native_event(&queued) {
                return Some(event);
            }
        }
    }

    fn focus(&mut self, object: ObjectId) -> Result<bool, WinUiError> {
        let element = self.ui_element(object)?;
        self.pending_focus_states
            .borrow_mut()
            .insert(object, ElementFocusState::Programmatic);
        match element.Focus(native::FocusState::Programmatic) {
            Ok(true) => {
                let pending_focus_states = Rc::clone(&self.pending_focus_states);
                let cleanup = native::DispatcherQueueHandler::new(local::task(move || {
                    pending_focus_states.borrow_mut().remove(&object);
                }));
                let accepted = native::DispatcherQueue::GetForCurrentThread()?
                    .TryEnqueueWithPriority(native::DispatcherQueuePriority::Low, &cleanup)?;
                // A dispatcher that is shutting down rejects the cleanup; clear the state now.
                if !accepted {
                    self.pending_focus_states.borrow_mut().remove(&object);
                }
                Ok(true)
            }
            Ok(false) => {
                self.pending_focus_states.borrow_mut().remove(&object);
                Ok(false)
            }
            Err(error) => {
                self.pending_focus_states.borrow_mut().remove(&object);
                Err(error.into())
            }
        }
    }

    fn apply_imperative(&mut self, request: ImperativeRequest) -> Result<(), WinUiError> {
        match request {
            ImperativeRequest::ShowMenu { object } => {
                if let Some(menu) = self.menus.get(&object)
                    && let Some(flyout) = &menu.flyout
                {
                    let element = self.ui_element(object)?;
                    let target = element.cast::<native::FrameworkElement>()?;
                    let _ = flyout.cast::<native::IFlyoutBase>()?.ShowAt(&target);
                }
            }
            ImperativeRequest::Focus { object, completion } => {
                completion.call(
                    self.focus(object)
                        .map_err(|error| integration_error(error.into())),
                );
            }
            ImperativeRequest::Notify {
                object,
                notification,
                completion,
            } => {
                completion.call(
                    self.notify(object, &notification)
                        .map_err(|error| integration_error(error.into())),
                );
            }
            ImperativeRequest::InitializeWebView2 { object, completion } => {
                let Some(Handle::Generated(GeneratedHandle::WebView2(control))) =
                    self.handles.get(&object)
                else {
                    completion.call(Err(IntegrationError::Unavailable));
                    return Ok(());
                };
                if let Ok(core) = control.CoreWebView2() {
                    completion.call(Ok(core.into()));
                    return Ok(());
                }
                if let Some(initialization) =
                    self.webview_initializations.borrow_mut().get_mut(&object)
                {
                    initialization.completions.push(completion);
                    return Ok(());
                }
                let setup = (|| {
                    let initializations = Rc::clone(&self.webview_initializations);
                    let initialized =
                        control.CoreWebView2Initialized(
                            local::handler::<native::WebView2, _, _>(move |sender, _| {
                                let result = sender
                                    .as_ref()
                                    .ok_or_else(windows_core::Error::empty)
                                    .and_then(|control| control.CoreWebView2())
                                    .map(Into::into)
                                    .map_err(integration_error);
                                complete_webview_initialization(&initializations, object, result);
                            }),
                        )?;
                    let framework = control.cast::<native::IFrameworkElement>()?;
                    let is_loaded = framework.IsLoaded()?;
                    Ok::<_, windows_core::Error>((initialized, framework, is_loaded))
                })();
                let (initialized, framework, is_loaded) = match setup {
                    Ok(setup) => setup,
                    Err(error) => {
                        completion.call(Err(integration_error(error)));
                        return Ok(());
                    }
                };
                let loaded = if is_loaded {
                    None
                } else {
                    let control = control.clone();
                    let initializations = Rc::clone(&self.webview_initializations);
                    let loaded = framework.Loaded(local::handler(move |_, _| {
                        let result = control.EnsureCoreWebView2Async();
                        match result {
                            Ok(action) => {
                                if let Some(initialization) =
                                    initializations.borrow_mut().get_mut(&object)
                                {
                                    initialization._action = Some(action);
                                }
                            }
                            Err(error) => complete_webview_initialization(
                                &initializations,
                                object,
                                Err(integration_error(error)),
                            ),
                        }
                    }));
                    match loaded {
                        Ok(loaded) => Some(loaded),
                        Err(error) => {
                            completion.call(Err(integration_error(error)));
                            return Ok(());
                        }
                    }
                };
                self.webview_initializations.borrow_mut().insert(
                    object,
                    WebViewInitialization {
                        _action: None,
                        _loaded: loaded,
                        _initialized: initialized,
                        completions: vec![completion],
                    },
                );
                if is_loaded {
                    match control.EnsureCoreWebView2Async() {
                        Ok(action) => {
                            if let Some(initialization) =
                                self.webview_initializations.borrow_mut().get_mut(&object)
                            {
                                initialization._action = Some(action);
                            }
                        }
                        Err(error) => complete_webview_initialization(
                            &self.webview_initializations,
                            object,
                            Err(integration_error(error)),
                        ),
                    }
                }
            }
            ImperativeRequest::ObserveSwapChainPanel {
                object,
                observation,
                binding,
                rendering,
                callback,
            } => {
                let Some(Handle::Generated(GeneratedHandle::SwapChainPanel(control))) =
                    self.handles.get(&object)
                else {
                    return Ok(());
                };
                let element = control.cast::<native::IFrameworkElement>()?;
                callback.call(SwapChainPanelEvent::Metrics {
                    binding: SwapChainPanelBinding::new(binding),
                    width: element.ActualWidth().unwrap_or(0.0),
                    height: element.ActualHeight().unwrap_or(0.0),
                    scale_x: control.CompositionScaleX().unwrap_or(1.0),
                    scale_y: control.CompositionScaleY().unwrap_or(1.0),
                });
                let size_callback = callback.clone();
                let size_control = control.clone();
                let size =
                    element.SizeChanged(local::handler::<_, native::SizeChangedEventArgs, _>(
                        move |_, args| {
                            if let Some(args) = args.as_ref()
                                && let Ok(size) = args.NewSize()
                            {
                                size_callback.call(SwapChainPanelEvent::Metrics {
                                    binding: SwapChainPanelBinding::new(binding),
                                    width: f64::from(size.width),
                                    height: f64::from(size.height),
                                    scale_x: size_control.CompositionScaleX().unwrap_or(1.0),
                                    scale_y: size_control.CompositionScaleY().unwrap_or(1.0),
                                });
                            }
                        },
                    ))?;
                let scale_callback = callback.clone();
                let scale_element = element;
                let scale =
                    control.CompositionScaleChanged(local::handler::<
                        native::SwapChainPanel,
                        _,
                        _,
                    >(move |sender, _| {
                        if let Some(sender) = sender.as_ref() {
                            scale_callback.call(SwapChainPanelEvent::Metrics {
                                binding: SwapChainPanelBinding::new(binding),
                                width: scale_element.ActualWidth().unwrap_or(0.0),
                                height: scale_element.ActualHeight().unwrap_or(0.0),
                                scale_x: sender.CompositionScaleX().unwrap_or(1.0),
                                scale_y: sender.CompositionScaleY().unwrap_or(1.0),
                            });
                        }
                    }))?;
                let rendering = if rendering {
                    Some(native::CompositionTarget::Rendering(local::handler(
                        move |_, _| {
                            callback.call(SwapChainPanelEvent::Rendering);
                        },
                    ))?)
                } else {
                    None
                };
                self.observations.insert(
                    (object, observation),
                    ObservationSubscription::SwapChainPanel {
                        _rendering: rendering,
                        _scale: scale,
                        _size: size,
                    },
                );
            }
            ImperativeRequest::RequestSwapChainPanelFrame { object, completion } => {
                if !matches!(
                    self.handles.get(&object),
                    Some(Handle::Generated(GeneratedHandle::SwapChainPanel(_)))
                ) {
                    completion.call(Err(IntegrationError::Unavailable));
                    return Ok(());
                }
                let queued_completion = completion.clone();
                let queued = native::DispatcherQueue::GetForCurrentThread().and_then(|queue| {
                    queue.TryEnqueueWithPriority(
                        native::DispatcherQueuePriority::Normal,
                        &native::DispatcherQueueHandler::new(local::task(move || {
                            queued_completion.call(Ok(()));
                        })),
                    )
                });
                match queued {
                    Ok(true) => {}
                    Ok(false) => completion.call(Err(IntegrationError::Unavailable)),
                    Err(error) => completion.call(Err(integration_error(error))),
                }
            }
            ImperativeRequest::SetSwapChain {
                object,
                swap_chain,
                completion,
            } => {
                let result = match self.handles.get(&object) {
                    Some(Handle::Generated(GeneratedHandle::SwapChainPanel(control))) => control
                        .cast::<native::ISwapChainPanelNative>()
                        .and_then(|panel| {
                            let swap_chain = swap_chain
                                .as_ref()
                                .map(Interface::cast::<native::IDXGISwapChain>)
                                .transpose()?;
                            unsafe { panel.SetSwapChain(swap_chain.as_ref()).ok() }
                        }),
                    _ => Err(windows_core::Error::new(
                        HRESULT(0x8000000E_u32 as i32),
                        "swap-chain panel unavailable",
                    )),
                }
                .map_err(integration_error);
                completion.call(result);
            }
            ImperativeRequest::SetNativeImageSource {
                object,
                source,
                completion,
            } => {
                let result = match self.handles.get(&object) {
                    Some(Handle::Generated(GeneratedHandle::Image(control))) => (|| {
                        let source = source
                            .as_ref()
                            .map(|source| source.cast::<native::ImageSource>())
                            .transpose()?;
                        self.event_queue
                            .discard_events(object, &IMAGE_SOURCE_EVENTS);
                        let managed = control.source.replace(false);
                        if let Err(error) = control.value.SetSource(source.as_ref()) {
                            control.source.set(managed);
                            return Err(error);
                        }
                        Ok(())
                    })(
                    ),
                    _ => Err(windows_core::Error::new(
                        HRESULT(0x8000000E_u32 as i32),
                        "image unavailable",
                    )),
                };
                if result.is_ok() && self.image_subscriptions.remove(&object).is_some() {
                    self.images.prune(NativeImageSource::is_pending);
                }
                completion.call(result.map_err(integration_error));
            }
            ImperativeRequest::ObserveImageScale {
                object,
                observation,
                callback,
            } => {
                let Some(Handle::Generated(GeneratedHandle::Image(control))) =
                    self.handles.get(&object)
                else {
                    return Ok(());
                };
                let element = control.value.cast::<native::UIElement>()?;
                let framework = control.value.cast::<native::IFrameworkElement>()?;
                let changed = Rc::new(RefCell::new(None));
                observe_xaml_scale(&element, &changed, callback.clone())?;
                let loaded_element = element;
                let loaded_changed = Rc::clone(&changed);
                let loaded = framework.Loaded(local::handler(move |_, _| {
                    _ = observe_xaml_scale(&loaded_element, &loaded_changed, callback.clone());
                }))?;
                self.observations.insert(
                    (object, observation),
                    ObservationSubscription::ImageScale {
                        _changed: changed,
                        _loaded: loaded,
                    },
                );
            }
            ImperativeRequest::ObserveCompositionHost {
                object,
                observation,
                callback,
            } => {
                let Some(Handle::Generated(GeneratedHandle::Grid(control))) =
                    self.handles.get(&object)
                else {
                    return Ok(());
                };
                let element = control.cast::<native::UIElement>()?;
                let framework = control.cast::<native::IFrameworkElement>()?;
                let visual = native::ElementCompositionPreview::GetElementVisual(&element)?;
                let compositor = visual.cast::<native::ICompositionObject>()?.Compositor()?;
                callback.call(CompositionHostEvent::Ready {
                    compositor: compositor.into(),
                    width: framework.ActualWidth().unwrap_or(0.0),
                    height: framework.ActualHeight().unwrap_or(0.0),
                    scale: xaml_scale(&element)?,
                });
                let size_callback = callback.clone();
                let size_element = element.clone();
                let size =
                    framework.SizeChanged(local::handler::<_, native::SizeChangedEventArgs, _>(
                        move |_, args| {
                            if let Some(args) = args.as_ref()
                                && let Ok(value) = args.NewSize()
                                && let Ok(scale) = xaml_scale(&size_element)
                            {
                                size_callback.call(CompositionHostEvent::Metrics {
                                    width: f64::from(value.width),
                                    height: f64::from(value.height),
                                    scale,
                                });
                            }
                        },
                    ))?;
                let changed = Rc::new(RefCell::new(None));
                let scale_callback = callback.clone();
                let scale_framework = framework.clone();
                observe_xaml_scale(
                    &element,
                    &changed,
                    Callback::new(move |scale| {
                        scale_callback.call(CompositionHostEvent::Metrics {
                            width: scale_framework.ActualWidth().unwrap_or(0.0),
                            height: scale_framework.ActualHeight().unwrap_or(0.0),
                            scale,
                        });
                    }),
                )?;
                let loaded_element = element;
                let loaded_changed = Rc::clone(&changed);
                let loaded_callback = callback;
                let loaded_framework = framework;
                let loaded = loaded_framework
                    .clone()
                    .Loaded(local::handler(move |_, _| {
                        let framework = loaded_framework.clone();
                        _ = observe_xaml_scale(
                            &loaded_element,
                            &loaded_changed,
                            Callback::new({
                                let callback = loaded_callback.clone();
                                move |scale| {
                                    callback.call(CompositionHostEvent::Metrics {
                                        width: framework.ActualWidth().unwrap_or(0.0),
                                        height: framework.ActualHeight().unwrap_or(0.0),
                                        scale,
                                    });
                                }
                            }),
                        );
                    }))?;
                self.observations.insert(
                    (object, observation),
                    ObservationSubscription::CompositionHost {
                        _changed: changed,
                        _loaded: loaded,
                        _size: size,
                    },
                );
            }
            ImperativeRequest::ObserveScrollView {
                object,
                observation,
                callback,
            } => {
                let Some(Handle::Generated(GeneratedHandle::ScrollView(control))) =
                    self.handles.get(&object)
                else {
                    return Ok(());
                };
                let last = Cell::new(scroll_view_metrics(control)?);
                let input = Rc::new(Cell::new(None));
                let handlers = ScrollInput::subscribe(control, &input)?;
                let requests = Rc::downgrade(&self.scroll_requests);
                callback.call(last.get());
                let report = Rc::new(move |view: &native::ScrollView| {
                    let Ok(mut metrics) = scroll_view_metrics(view) else {
                        return;
                    };
                    // Cache only geometry so an input flag cannot cause a duplicate report.
                    let old = last.replace(metrics);
                    if old == metrics {
                        return;
                    }
                    let state = view.State().unwrap_or_default();
                    let Some(requests) = requests.upgrade() else {
                        return;
                    };
                    metrics.user_initiated = user_scrolled(
                        old,
                        metrics,
                        state,
                        input.get(),
                        requests.borrow().get(&object).map(|r| &r.tracking),
                    );
                    callback.call(metrics);
                });
                let view_report = Rc::clone(&report);
                let view = control.ViewChanged(local::handler::<native::ScrollView, _, _>(
                    move |sender, _| {
                        if let Some(sender) = sender.as_ref() {
                            view_report(sender);
                        }
                    },
                ))?;
                let extent_report = Rc::clone(&report);
                let extent = control.ExtentChanged(local::handler::<native::ScrollView, _, _>(
                    move |sender, _| {
                        if let Some(sender) = sender.as_ref() {
                            extent_report(sender);
                        }
                    },
                ))?;
                let size_control = control.clone();
                let size =
                    control
                        .cast::<native::IFrameworkElement>()?
                        .SizeChanged(local::handler::<_, native::SizeChangedEventArgs, _>(
                            move |_, _| report(&size_control),
                        ))?;
                self.observations.insert(
                    (object, observation),
                    ObservationSubscription::ScrollView {
                        _input: handlers,
                        _view: view,
                        _extent: extent,
                        _size: size,
                    },
                );
            }
            ImperativeRequest::ScrollSelectedIntoView {
                object,
                index,
                completion,
            } => {
                let Some(Handle::Generated(GeneratedHandle::ListView(list))) =
                    self.handles.get(&object)
                else {
                    completion.call(Err(IntegrationError::Unavailable));
                    return Ok(());
                };
                let scroll = || -> windows_core::Result<()> {
                    let selector = list.value.cast::<native::ISelector>()?;
                    if usize::try_from(selector.SelectedIndex()?).ok() != Some(index) {
                        return Ok(());
                    }
                    list.value
                        .cast::<native::IListViewBase>()?
                        .ScrollIntoView(&selector.SelectedItem()?)
                };
                completion.call(scroll().map_err(integration_error));
            }
            ImperativeRequest::ScrollTo {
                object,
                horizontal_offset,
                vertical_offset,
                animate,
                completion,
            } => {
                let Some(Handle::Generated(GeneratedHandle::ScrollView(control))) =
                    self.handles.get(&object)
                else {
                    completion.call(Err(IntegrationError::Unavailable));
                    return Ok(());
                };
                if !self.scroll_requests.borrow().contains_key(&object) {
                    let requests = Rc::downgrade(&self.scroll_requests);
                    let completed = control.ScrollCompleted(local::handler::<
                        native::ScrollView,
                        native::ScrollingScrollCompletedEventArgs,
                        _,
                    >(
                        move |sender, args| {
                            let (Some(sender), Some(args)) = (sender.as_ref(), args.as_ref())
                            else {
                                return;
                            };
                            let Ok(id) = args.CorrelationId() else {
                                return;
                            };
                            let Some(requests) = requests.upgrade() else {
                                return;
                            };
                            let (request, issuing) = {
                                let mut scrolls = requests.borrow_mut();
                                let Some(entry) = scrolls.get_mut(&object) else {
                                    return;
                                };
                                (entry.tracking.pending.remove(&id), entry.tracking.issuing)
                            };
                            let result = scroll_view_metrics(sender).map_err(integration_error);
                            if let Some(request) = request {
                                request.completion.call(result);
                            } else if issuing {
                                SYNC_COMPLETED_SCROLLS.with(|completed| {
                                    completed.borrow_mut().insert((object, id), result);
                                });
                            }
                        },
                    ))?;
                    self.scroll_requests.borrow_mut().insert(
                        object,
                        ScrollRequests {
                            _completed: completed,
                            tracking: ScrollTracking::default(),
                        },
                    );
                }
                let mode = if animate {
                    native::ScrollingAnimationMode::Auto
                } else {
                    native::ScrollingAnimationMode::Disabled
                };
                // ViewChanged and ScrollCompleted can re-enter during ScrollToWithOptions,
                // before we have a correlation id.
                let requests = &self.scroll_requests;
                requests
                    .borrow_mut()
                    .get_mut(&object)
                    .unwrap()
                    .tracking
                    .issuing = true;
                let id = native::ScrollingScrollOptions::CreateInstance(mode).and_then(|options| {
                    control.ScrollToWithOptions(horizontal_offset, vertical_offset, &options)
                });
                let immediate = {
                    let mut scrolls = requests.borrow_mut();
                    let tracking = &mut scrolls.get_mut(&object).unwrap().tracking;
                    SYNC_COMPLETED_SCROLLS.with(|completed| {
                        resolve_scroll_id(
                            object,
                            id,
                            horizontal_offset,
                            vertical_offset,
                            tracking,
                            &mut completed.borrow_mut(),
                            completion,
                        )
                    })
                };
                if let Some((callback, result)) = immediate {
                    callback.call(result);
                }
            }
            ImperativeRequest::RevokeObservation {
                object,
                observation,
            } => {
                self.observations.remove(&(object, observation));
            }
            ImperativeRequest::SetCompositionChildVisual {
                object,
                visual,
                completion,
            } => {
                let result = match self.handles.get(&object) {
                    Some(Handle::Generated(GeneratedHandle::Grid(control))) => {
                        control.cast::<native::UIElement>().and_then(|element| {
                            visual
                                .as_ref()
                                .map(|visual| visual.cast::<native::Visual>())
                                .transpose()
                                .and_then(|visual| {
                                    native::ElementCompositionPreview::SetElementChildVisual(
                                        &element,
                                        visual.as_ref(),
                                    )
                                })
                        })
                    }
                    _ => Err(windows_core::Error::new(
                        HRESULT(0x8000000E_u32 as i32),
                        "composition host unavailable",
                    )),
                }
                .map_err(integration_error);
                completion.call(result);
            }
        }
        Ok(())
    }
}

type SyncScrollCompletion = Result<ScrollViewMetrics, IntegrationError>;

thread_local! {
    static SYNC_COMPLETED_SCROLLS: RefCell<HashMap<(ObjectId, i32), SyncScrollCompletion>> =
        RefCell::new(HashMap::new());
}

fn resolve_scroll_id(
    object: ObjectId,
    id: windows_core::Result<i32>,
    horizontal_offset: f64,
    vertical_offset: f64,
    tracking: &mut ScrollTracking,
    sync_completed: &mut HashMap<(ObjectId, i32), SyncScrollCompletion>,
    completion: Callback<Result<ScrollViewMetrics, IntegrationError>>,
) -> Option<(
    Callback<Result<ScrollViewMetrics, IntegrationError>>,
    SyncScrollCompletion,
)> {
    tracking.issuing = false;
    match id {
        // WinUI returns -1 without raising ScrollCompleted when it takes no action,
        // such as before the template is applied or when there is no content.
        Ok(-1) => {
            sync_completed.retain(|&(obj, _), _| obj != object);
            Some((completion, Err(IntegrationError::Unavailable)))
        }
        Ok(id) => {
            let sync = sync_completed.remove(&(object, id));
            sync_completed.retain(|&(obj, _), _| obj != object);
            if let Some(result) = sync {
                return Some((completion, result));
            }
            tracking.issued = Some(Instant::now());
            tracking
                .pending
                .insert(
                    id,
                    PendingScroll {
                        target: (horizontal_offset, vertical_offset),
                        completion,
                    },
                )
                .map(|previous| (previous.completion, Err(IntegrationError::Unavailable)))
        }
        Err(error) => {
            sync_completed.retain(|&(obj, _), _| obj != object);
            Some((completion, Err(integration_error(error))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metrics() -> ScrollViewMetrics {
        ScrollViewMetrics {
            user_initiated: false,
            horizontal_offset: 12.0,
            vertical_offset: 34.0,
            viewport_width: 200.0,
            viewport_height: 150.0,
            extent_width: 500.0,
            extent_height: 600.0,
        }
    }

    #[test]
    fn scroll_to_dispatches_sync_completion_and_cancels_displaced_id() {
        let object = ObjectId::test(7);
        let mut tracking = ScrollTracking {
            issuing: true,
            ..Default::default()
        };
        let mut sync_completed = HashMap::new();
        sync_completed.insert((object, 42), Ok(sample_metrics()));

        let seen = Rc::new(RefCell::new(None));
        let seen_copy = Rc::clone(&seen);
        let immediate = resolve_scroll_id(
            object,
            Ok(42),
            12.0,
            34.0,
            &mut tracking,
            &mut sync_completed,
            Callback::new(move |result| {
                seen_copy.replace(Some(result));
            }),
        );
        assert!(!tracking.issuing);
        assert!(tracking.pending.is_empty());
        assert!(sync_completed.is_empty());
        let (cb, res) = immediate.expect("sync completion dispatched immediately");
        cb.call(res);
        assert_eq!(seen.borrow().as_ref().unwrap().unwrap().vertical_offset, 34.0);

        let first_result = Rc::new(RefCell::new(None));
        let first_copy = Rc::clone(&first_result);
        tracking.issuing = true;
        assert!(
            resolve_scroll_id(
                object,
                Ok(9),
                0.0,
                10.0,
                &mut tracking,
                &mut sync_completed,
                Callback::new(move |result| {
                    first_copy.replace(Some(result));
                }),
            )
            .is_none()
        );
        tracking.issuing = true;
        let displaced = resolve_scroll_id(
            object,
            Ok(9),
            0.0,
            20.0,
            &mut tracking,
            &mut sync_completed,
            Callback::new(|_| {}),
        );
        let (cb, res) = displaced.expect("displaced pending scroll cancelled");
        cb.call(res);
        assert_eq!(
            first_result.borrow().as_ref().unwrap(),
            &Err(IntegrationError::Unavailable)
        );
        assert_eq!(tracking.pending.get(&9).unwrap().target, (0.0, 20.0));

        tracking.issuing = true;
        let noop = resolve_scroll_id(
            object,
            Ok(-1),
            0.0,
            0.0,
            &mut tracking,
            &mut sync_completed,
            Callback::new(|_| {}),
        );
        assert!(matches!(noop, Some((_, Err(IntegrationError::Unavailable)))));
    }

    #[test]
    fn resolve_scroll_id_clears_stale_sync_entries_on_ok_id() {
        let object = ObjectId::test(3);
        let other = ObjectId::test(4);
        let mut tracking = ScrollTracking {
            issuing: true,
            issued: None,
            pending: HashMap::new(),
        };
        let mut sync_completed = HashMap::new();
        sync_completed.insert((object, 1), Ok(sample_metrics()));
        sync_completed.insert((object, 2), Ok(sample_metrics()));
        sync_completed.insert((other, 99), Ok(sample_metrics()));

        // Completing Ok(2) removes both (object, 2) and stale (object, 1), leaving `other`.
        let immediate = resolve_scroll_id(
            object,
            Ok(2),
            0.0,
            0.0,
            &mut tracking,
            &mut sync_completed,
            Callback::new(|_| {}),
        );
        assert!(immediate.is_some());
        assert!(!sync_completed.contains_key(&(object, 1)));
        assert!(!sync_completed.contains_key(&(object, 2)));
        assert!(sync_completed.contains_key(&(other, 99)));

        // Non-sync Ok(5) still purges any stale entries for `object` without touching `other`.
        sync_completed.insert((object, 3), Ok(sample_metrics()));
        tracking.issuing = true;
        assert!(
            resolve_scroll_id(
                object,
                Ok(5),
                0.0,
                0.0,
                &mut tracking,
                &mut sync_completed,
                Callback::new(|_| {}),
            )
            .is_none()
        );
        assert!(!sync_completed.contains_key(&(object, 3)));
        assert!(sync_completed.contains_key(&(other, 99)));
    }
}
