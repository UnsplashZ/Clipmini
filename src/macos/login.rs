//! Real SMAppService login-item status and control.
//!
//! Every query goes to the system; no stored boolean mirrors registration.
//! Registration is only performed when the user explicitly changes the
//! setting.

use objc2_service_management::{SMAppService, SMAppServiceStatus};

use super::bridge;

/// The login-item state reported by the system for the main app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginStatus {
    Disabled,
    Enabled,
    RequiresApproval,
    NotFound,
}

fn map_status(status: SMAppServiceStatus) -> LoginStatus {
    if status == SMAppServiceStatus::Enabled {
        LoginStatus::Enabled
    } else if status == SMAppServiceStatus::RequiresApproval {
        LoginStatus::RequiresApproval
    } else if status == SMAppServiceStatus::NotFound {
        LoginStatus::NotFound
    } else {
        LoginStatus::Disabled
    }
}

/// Returns the current login-item status for the main application.
pub fn status() -> LoginStatus {
    bridge::pool(|| {
        bridge::guard(|| {
            let service = unsafe { SMAppService::mainAppService() };
            map_status(unsafe { service.status() })
        })
        .unwrap_or(LoginStatus::NotFound)
    })
}

/// Enables or disables launch-at-login and returns the system's real status.
///
/// On failure the system-provided description is returned and no local state
/// pretends the operation succeeded.
pub fn set_enabled(enabled: bool) -> Result<LoginStatus, String> {
    bridge::pool(|| {
        bridge::guard(|| {
            let service = unsafe { SMAppService::mainAppService() };
            let current = map_status(unsafe { service.status() });
            if enabled && matches!(current, LoginStatus::Enabled | LoginStatus::RequiresApproval) {
                return Ok(current);
            }
            if !enabled && current == LoginStatus::Disabled {
                return Ok(current);
            }
            if enabled {
                unsafe { service.registerAndReturnError() }
            } else {
                unsafe { service.unregisterAndReturnError() }
            }
            .map_err(|error| error.localizedDescription().to_string())?;
            Ok(map_status(unsafe { service.status() }))
        })
        .unwrap_or_else(|| Err("login item operation raised an Objective-C exception".into()))
    })
}

/// Opens System Settings at the Login Items panel.
pub fn open_settings() {
    bridge::pool(|| {
        let _ = bridge::guard(|| unsafe { SMAppService::openSystemSettingsLoginItems() });
    });
}
