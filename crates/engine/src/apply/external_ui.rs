use std::path::{Component, Path};
use std::sync::Arc;

use concord_config::ConfigError;
use concord_config::general::General;
use concord_net::file_server::ServedDir;
use concord_platform::HomeDir;

/// What the controller serves, and what fills it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExternalUi {
    pub served: ServedDir,
    /// Where `external-ui-url` is unpacked: `external-ui-name` inside the directory served.
    pub dir: std::path::PathBuf,
    pub url: String,
}

/// The directory the controller serves for `external-ui`: any inside the home directory, as
/// mihomo's `IsSafePath` takes it, the home directory itself included.
pub(crate) fn check(
    home: &Arc<HomeDir>,
    general: &General,
) -> Result<Option<ExternalUi>, ConfigError> {
    let name = &general.external_ui_name;
    if !name.is_empty() && !is_local(Path::new(name)) {
        return Err(ConfigError::new(format!(
            "external-ui-name: not a path inside external-ui: {name}"
        )));
    }
    let dir = &general.external_ui;
    if dir.is_empty() {
        return Ok(None);
    }
    let served = ServedDir::of_profile(home, dir)
        .map_err(|err| ConfigError::new(format!("external-ui: {err}: {dir}")))?;
    Ok(Some(ExternalUi {
        dir: served.path().join(name),
        url: general.external_ui_url.clone(),
        served,
    }))
}

/// Go's `filepath.IsLocal`, mihomo's check of the name.
fn is_local(name: &Path) -> bool {
    let mut depth = 0usize;
    for component in name.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => match depth.checked_sub(1) {
                Some(above) => depth = above,
                None => return false,
            },
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}
