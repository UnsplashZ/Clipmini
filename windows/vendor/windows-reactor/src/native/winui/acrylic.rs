//! Desktop Acrylic for windows that stay non-activating.
//!
//! WinUI's `DesktopAcrylicBackdrop` swaps to its opaque fallback color while
//! the window is not the active input window. A `WS_EX_NOACTIVATE` transient
//! surface such as the hover preview therefore never shows Acrylic through the
//! XAML backdrop. Driving `DesktopAcrylicController` directly keeps
//! `IsInputActive` set while the window still does not take focus.

#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals)]

use super::bindings as native;
use std::cell::Cell;
use windows_core::{GUID, HRESULT, IInspectable, IUnknown, Interface};

windows_core::imp::define_winrt_interface!(
    ICompositionSupportsSystemBackdrop,
    ICompositionSupportsSystemBackdrop_Vtbl,
    0x397dafe4_b6c2_5bb9_951d_f5707de8b7bc
);
#[repr(C)]
pub struct ICompositionSupportsSystemBackdrop_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    SystemBackdrop: usize,
    SetSystemBackdrop: usize,
}

windows_core::imp::define_winrt_interface!(
    ISystemBackdropConfiguration,
    ISystemBackdropConfiguration_Vtbl,
    0xebcce1b9_0e0c_5431_ab0e_00f3f0669962
);
#[repr(C)]
pub struct ISystemBackdropConfiguration_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    HighContrastBackgroundColor: usize,
    SetHighContrastBackgroundColor: usize,
    IsHighContrast: usize,
    SetIsHighContrast: unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> HRESULT,
    IsInputActive: usize,
    SetIsInputActive: unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> HRESULT,
    Theme: usize,
    SetTheme: unsafe extern "system" fn(*mut core::ffi::c_void, i32) -> HRESULT,
}
impl ISystemBackdropConfiguration {
    fn set_is_input_active(&self, value: bool) -> windows_core::Result<()> {
        unsafe { (Interface::vtable(self).SetIsInputActive)(Interface::as_raw(self), value).ok() }
    }

    fn set_theme(&self, value: i32) -> windows_core::Result<()> {
        unsafe { (Interface::vtable(self).SetTheme)(Interface::as_raw(self), value).ok() }
    }
}

windows_core::imp::define_winrt_interface!(
    IDesktopAcrylicController,
    IDesktopAcrylicController_Vtbl,
    0x7c20a6af_8eb3_5f08_bdfc_6d35e35dfe45
);
#[repr(C)]
pub struct IDesktopAcrylicController_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    FallbackColor: usize,
    SetFallbackColor: usize,
    LuminosityOpacity: usize,
    SetLuminosityOpacity: usize,
    TintColor: usize,
    SetTintColor: usize,
    TintOpacity: usize,
    SetTintOpacity: usize,
}

windows_core::imp::define_winrt_interface!(
    ISystemBackdropControllerWithTargets,
    ISystemBackdropControllerWithTargets_Vtbl,
    0x9c56fe7c_98eb_5f89_ad97_dad57fc30c8c
);
#[repr(C)]
pub struct ISystemBackdropControllerWithTargets_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    State: usize,
    AddSystemBackdropTarget: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> HRESULT,
    RemoveAllSystemBackdropTargets: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
    RemoveSystemBackdropTarget: usize,
    SetSystemBackdropConfiguration:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut core::ffi::c_void) -> HRESULT,
    StateChanged: usize,
    RemoveStateChanged: usize,
}
impl ISystemBackdropControllerWithTargets {
    fn add_system_backdrop_target(
        &self,
        target: &ICompositionSupportsSystemBackdrop,
    ) -> windows_core::Result<bool> {
        let mut added = false;
        unsafe {
            (Interface::vtable(self).AddSystemBackdropTarget)(
                Interface::as_raw(self),
                Interface::as_raw(target),
                &mut added,
            )
            .ok()?;
        }
        Ok(added)
    }

    fn set_system_backdrop_configuration(
        &self,
        configuration: &ISystemBackdropConfiguration,
    ) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(self).SetSystemBackdropConfiguration)(
                Interface::as_raw(self),
                Interface::as_raw(configuration),
            )
            .ok()
        }
    }

    fn remove_all_system_backdrop_targets(&self) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(self).RemoveAllSystemBackdropTargets)(Interface::as_raw(self)).ok()
        }
    }
}

windows_core::imp::define_winrt_interface!(
    IClosable,
    IClosable_Vtbl,
    0x30d5a829_7fa4_4026_83bb_d75bae4ea99e
);
#[repr(C)]
pub struct IClosable_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    Close: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
}
impl IClosable {
    pub(crate) fn close(&self) -> windows_core::Result<()> {
        unsafe { (Interface::vtable(self).Close)(Interface::as_raw(self)).ok() }
    }
}

#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopAcrylicController(IUnknown);
windows_core::imp::interface_hierarchy!(DesktopAcrylicController, IUnknown, IInspectable);
impl DesktopAcrylicController {
    fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|factory| factory.ActivateInstance::<Self>())
    }

    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            DesktopAcrylicController,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for DesktopAcrylicController {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IDesktopAcrylicController>();
}
unsafe impl Interface for DesktopAcrylicController {
    type Vtable = <IDesktopAcrylicController as Interface>::Vtable;
    const IID: GUID = <IDesktopAcrylicController as Interface>::IID;
    const INSPECTABLE: bool = true;
}
impl core::ops::Deref for DesktopAcrylicController {
    type Target = IDesktopAcrylicController;
    fn deref(&self) -> &Self::Target {
        unsafe { core::mem::transmute(self) }
    }
}
impl windows_core::RuntimeName for DesktopAcrylicController {
    const NAME: &'static str = "Microsoft.UI.Composition.SystemBackdrops.DesktopAcrylicController";
}

#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemBackdropConfiguration(IUnknown);
windows_core::imp::interface_hierarchy!(SystemBackdropConfiguration, IUnknown, IInspectable);
impl SystemBackdropConfiguration {
    fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|factory| factory.ActivateInstance::<Self>())
    }

    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            SystemBackdropConfiguration,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for SystemBackdropConfiguration {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, ISystemBackdropConfiguration>();
}
unsafe impl Interface for SystemBackdropConfiguration {
    type Vtable = <ISystemBackdropConfiguration as Interface>::Vtable;
    const IID: GUID = <ISystemBackdropConfiguration as Interface>::IID;
    const INSPECTABLE: bool = true;
}
impl core::ops::Deref for SystemBackdropConfiguration {
    type Target = ISystemBackdropConfiguration;
    fn deref(&self) -> &Self::Target {
        unsafe { core::mem::transmute(self) }
    }
}
impl windows_core::RuntimeName for SystemBackdropConfiguration {
    const NAME: &'static str =
        "Microsoft.UI.Composition.SystemBackdrops.SystemBackdropConfiguration";
}

/// System backdrop theme values from `Microsoft.UI.Composition.SystemBackdrops.SystemBackdropTheme`.
pub(crate) mod theme {
    pub(crate) const DEFAULT: i32 = 0;
    pub(crate) const LIGHT: i32 = 1;
    pub(crate) const DARK: i32 = 2;
}

/// Active Desktop Acrylic that does not depend on window activation.
pub(crate) struct InactiveAcrylic {
    controller: DesktopAcrylicController,
    configuration: ISystemBackdropConfiguration,
    closed: Cell<bool>,
}

impl InactiveAcrylic {
    pub(crate) fn new(target: &native::Window, theme: i32) -> windows_core::Result<Self> {
        let configuration =
            SystemBackdropConfiguration::new()?.cast::<ISystemBackdropConfiguration>()?;
        configuration.set_is_input_active(true)?;
        configuration.set_theme(theme)?;
        let target = target.cast::<ICompositionSupportsSystemBackdrop>()?;
        // Configuration may fail after attachment. Own the controller before
        // binding so Drop detaches it before the XAML fallback is installed.
        let acrylic = Self {
            controller: DesktopAcrylicController::new()?,
            configuration,
            closed: Cell::new(false),
        };
        let with_targets = acrylic
            .controller
            .cast::<ISystemBackdropControllerWithTargets>()?;
        if !with_targets.add_system_backdrop_target(&target)? {
            return Err(windows_core::Error::from_hresult(HRESULT(
                0x80004005_u32 as i32,
            )));
        }
        with_targets.set_system_backdrop_configuration(&acrylic.configuration)?;
        Ok(acrylic)
    }

    pub(crate) fn set_theme(&self, theme: i32) {
        let _ = self.configuration.set_theme(theme);
    }

    pub(crate) fn mark_closed(&self) {
        self.closed.set(true);
    }
}

fn drop_inactive_acrylic(
    closed: bool,
    remove_targets: impl FnOnce(),
    close_controller: impl FnOnce(),
) {
    if !closed {
        remove_targets();
    }
    close_controller();
}

impl Drop for InactiveAcrylic {
    fn drop(&mut self) {
        drop_inactive_acrylic(
            self.closed.get(),
            || {
                if let Ok(with_targets) = self
                    .controller
                    .cast::<ISystemBackdropControllerWithTargets>()
                {
                    let _ = with_targets.remove_all_system_backdrop_targets();
                }
            },
            || {
                if let Ok(closable) = self.controller.cast::<IClosable>() {
                    let _ = closable.close();
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_guard_skips_removing_backdrop_targets() {
        let mut removed = false;
        let mut closed = false;
        drop_inactive_acrylic(true, || removed = true, || closed = true);
        assert!(!removed);
        assert!(closed);

        let mut removed = false;
        let mut closed = false;
        drop_inactive_acrylic(false, || removed = true, || closed = true);
        assert!(removed);
        assert!(closed);
    }
}
