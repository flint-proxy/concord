//! `external-ui-url`: fills the `external-ui` directory with a dashboard, as mihomo's
//! `component/updater/update_ui.go` does.

use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use concord_common::budget::DEFAULT_RESOURCE_LIMIT;
use concord_download::{FetchRequest, Spilled};
use concord_platform::{HomeDir, HomeEntry};

use super::providers::request_failure;
use super::{Engine, NOT_INITIALIZED};
use crate::apply::external_ui::ExternalUi;
use crate::error::Failure;
use crate::resources;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(90);
/// Inside the directory it fills, which may be a volume of its own. Left there by a core that was
/// killed on the way, it marks the directory as not filled.
const UNPACKED: &str = ".dashboard.tmp";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dashboard {
    Installed,
    Kept,
}

impl Engine {
    pub async fn download_dashboard(&self, only_missing: bool) -> Result<Dashboard, Failure> {
        let _one = self.resources.dashboard().lock().await;
        let Some(ui) = self.external_ui().await else {
            return Ok(Dashboard::Kept);
        };
        let home = self.home().ok_or_else(|| Failure::core(NOT_INITIALIZED))?;
        if ui.dir == home.root() {
            return Err(Failure::core(
                "external-ui: a dashboard is not unpacked over the home directory",
            ));
        }
        let tasks = self.env.proxy_tasks.tasks();
        if only_missing {
            let (home, dir) = (home.clone(), ui.dir.clone());
            let filled = tasks.spawn_blocking(move || holds_anything(&home, &dir));
            if joined(filled.await)? {
                return Ok(Dashboard::Kept);
            }
        }
        self.ensure_own_route().await?;
        let request = FetchRequest {
            url: ui.url.clone(),
            headers: Vec::new(),
            via_proxy: None,
            limit: DEFAULT_RESOURCE_LIMIT,
            timeout: DOWNLOAD_TIMEOUT,
        };
        let fetcher = self.resources.fetcher();
        let archive = resources::download_spilled_ok(&**fetcher, request, &home, home.root()).await;
        let archive = archive.map_err(|err| request_failure(err, None))?;
        // The profile may have named another dashboard meanwhile, or the user put one there.
        if self.external_ui().await.as_ref() != Some(&ui) {
            return Ok(Dashboard::Kept);
        }
        let installed = tasks.spawn_blocking(move || {
            if only_missing && holds_anything(&home, &ui.dir)? {
                return Ok(Dashboard::Kept);
            }
            install(&home, &ui.dir, &archive).map(|()| Dashboard::Installed)
        });
        joined(installed.await)
    }

    async fn external_ui(&self) -> Option<ExternalUi> {
        let state = self.config.turn.lock().await;
        state.applied.as_ref()?.external_ui.clone()
    }
}

fn joined<T, E: std::fmt::Display>(done: Result<io::Result<T>, E>) -> Result<T, Failure> {
    done.map_err(|err| Failure::core(err.to_string()))?
        .map_err(|err| Failure::core(format!("external-ui: {err}")))
}

fn entries(home: &HomeDir, dir: &Path) -> io::Result<Vec<(String, bool)>> {
    match home.open_read_entry(dir) {
        Ok(HomeEntry::Dir(entries)) => entries.read_entries(),
        Ok(HomeEntry::File { .. }) => Err(io::ErrorKind::NotADirectory.into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn holds_anything(home: &HomeDir, dir: &Path) -> io::Result<bool> {
    let entries = entries(home, dir)?;
    Ok(!entries.is_empty() && !entries.iter().any(|(name, _)| name == UNPACKED))
}

/// The dashboard there is touched only once the new one is whole on the same volume.
fn install(home: &HomeDir, dir: &Path, archive: &Spilled) -> io::Result<()> {
    let unpacked = dir.join(UNPACKED);
    home.remove_dir_confined(&unpacked)?;
    let installed = unpack(home, &unpacked, archive).and_then(|root| {
        let mut old = entries(home, dir)?;
        old.retain(|(name, _)| name != UNPACKED);
        // A link there cannot be removed: found before anything is.
        for (name, _) in &old {
            home.confine(dir.join(name))?;
        }
        for (name, is_dir) in old {
            match is_dir {
                true => home.remove_dir_confined(dir.join(name))?,
                false => home.remove_file(dir.join(name))?,
            }
        }
        for (name, is_dir) in entries(home, &root)? {
            place(home, &root.join(&name), &dir.join(&name), is_dir)?;
        }
        Ok(())
    });
    let removed = home.remove_dir_confined(&unpacked);
    installed.and(removed)
}

/// Where the dashboard starts: mihomo leaves out a single directory that holds everything.
fn unpack(home: &HomeDir, into: &Path, archive: &Spilled) -> io::Result<PathBuf> {
    let mut left = DEFAULT_RESOURCE_LIMIT;
    each_file(archive, |path, body| {
        home.replace_atomic_with(into.join(path), |out| {
            let written = io::copy(&mut body.take(left + 1), out)?;
            // An empty file still takes a block.
            left = left
                .checked_sub(written.next_multiple_of(4096).max(4096))
                .ok_or_else(|| io::Error::other("the archive unpacks to more than a dashboard"))?;
            Ok(())
        })
        .map_err(io::Error::from)
    })?;
    match entries(home, into)?.as_slice() {
        [] => Err(io::Error::other("the archive holds no files")),
        [(name, true)] => Ok(into.join(name)),
        _ => Ok(into.to_path_buf()),
    }
}

fn place(home: &HomeDir, from: &Path, to: &Path, is_dir: bool) -> io::Result<()> {
    match home.rename(from, to) {
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {}
        done => return done,
    }
    if !is_dir {
        let mut file = home.open_read(from)?;
        let copied = home.replace_atomic_with(to, |out| io::copy(&mut file, out).map(drop));
        return copied.map_err(io::Error::from);
    }
    for (name, is_dir) in entries(home, from)? {
        place(home, &from.join(&name), &to.join(&name), is_dir)?;
    }
    Ok(())
}

fn each_file(
    archive: &Spilled,
    mut take: impl FnMut(PathBuf, &mut dyn Read) -> io::Result<()>,
) -> io::Result<()> {
    let mut reader = archive.reader()?;
    let mut magic = [0; 4];
    reader.read_exact(&mut magic)?;
    reader.rewind()?;
    match magic {
        [b'P', b'K', 3, 4] => {
            let mut zip = zip::ZipArchive::new(reader).map_err(io::Error::other)?;
            for index in 0..zip.len() {
                let mut file = zip.by_index(index).map_err(io::Error::other)?;
                if file.is_file() && !file.is_symlink() {
                    let path = inside(Path::new(&*file.name().map_err(io::Error::other)?))?;
                    take(path, &mut file)?;
                }
            }
        }
        [0x1f, 0x8b, ..] => {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(reader));
            for entry in tar.entries()? {
                let mut entry = entry?;
                if entry.header().entry_type().is_file() {
                    take(inside(&entry.path()?)?, &mut entry)?;
                }
            }
        }
        _ => return Err(io::Error::other("neither a zip nor a tar.gz archive")),
    }
    Ok(())
}

fn inside(path: &Path) -> io::Result<PathBuf> {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::other("the archive names a file outside itself"));
            }
        }
    }
    match clean.as_os_str().is_empty() {
        true => Err(io::Error::other("the archive names a file with no name")),
        false => Ok(clean),
    }
}
