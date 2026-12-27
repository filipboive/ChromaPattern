//! Persistent keys for individual media and the direct children of a folder.
//! A document grant is an access path. Resolve it before hashing so separate
//! file and folder grants can refer to the same saved episode.
use gio::prelude::*;
use std::{
    collections::HashMap,
    ffi::OsString,
    fs, io,
    os::unix::ffi::OsStringExt,
    path::{Component, Path, PathBuf},
};

pub(crate) fn file_hash_identifier(uri: &str) -> String {
    file_key_and_path(uri).0
}

/// Reuse the document portal lookup for the local crash report.
pub(crate) fn file_key_and_path(uri: &str) -> (String, Option<PathBuf>) {
    key_and_path(uri, std::env::var_os("FLATPAK_ID").is_some())
}

/// `file_hash_identifier` with the Flatpak branch chosen by the caller, so both
/// branches can be tested without changing the process environment.
fn file_hash_identifier_with(uri: &str, flatpak: bool) -> String {
    key_and_path(uri, flatpak).0
}

fn key_and_path(uri: &str, flatpak: bool) -> (String, Option<PathBuf>) {
    if flatpak && let Some(path) = get_file_location(&gio::File::for_uri(uri)).path() {
        return (path_checksum(&path), Some(path));
    }
    (identity_checksum(uri), None)
}

// Preserve existing UTF-8 keys without merging names that display the same
// replacement character for different non-UTF-8 bytes.
fn path_checksum(path: &Path) -> String {
    checksum_bytes(path.as_os_str().as_encoded_bytes())
}

pub(crate) fn identity_checksum(source: &str) -> String {
    checksum_bytes(source.as_bytes())
}

fn checksum_bytes(source: &[u8]) -> String {
    glib::compute_checksum_for_data(glib::ChecksumType::Sha256, source)
        .map(|checksum| checksum.to_string())
        .unwrap_or_default()
}

fn document_roots() -> [String; 2] {
    let runtime = glib::user_runtime_dir().to_string_lossy().into_owned();
    [format!("{runtime}/doc/"), "/run/flatpak/doc/".to_string()]
}

/// A single-file grant sits directly below the synthetic document ID.
/// A child of a granted directory has at least one more path component.
pub(crate) fn is_single_file_grant(file: &gio::File) -> bool {
    file.path().is_some_and(|path| {
        document_path(&path, &document_roots())
            .is_some_and(|(_, relative)| relative.components().count() == 2)
    })
}

/// Run on the discovery worker, before deriving any playback or history URI.
/// A launcher can send a literal filename as a file: URI. GIO may already
/// have stripped a fragment or query and interpreted a percent escape.
pub(crate) fn resolve_document_open(file: &gio::File) -> io::Result<gio::File> {
    resolve_document_under(file, &document_roots())
}

fn document_path<'a>(path: &'a Path, roots: &'a [String]) -> Option<(&'a Path, &'a Path)> {
    roots.iter().map(Path::new).find_map(|root| {
        let relative = path.strip_prefix(root).ok()?;
        Some((root, relative))
    })
}

fn resolve_document_under(file: &gio::File, roots: &[String]) -> io::Result<gio::File> {
    let Some(path) = file.path() else {
        return resolve_malformed_uri(file, roots);
    };
    let Some((root, relative)) = document_path(&path, roots) else {
        return Ok(file.clone());
    };
    // A leading '#' or '?' leaves only the grant directory. Otherwise an
    // existing path always wins, even if its name looks like URI syntax.
    let prefix = if path.parent() == Some(root) {
        b"".as_slice()
    } else {
        match path.symlink_metadata() {
            Ok(info) if info.is_dir() => return Err(io::ErrorKind::IsADirectory.into()),
            Ok(_) => return Ok(file.clone()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        path.file_name().unwrap_or_default().as_encoded_bytes()
    };
    let entry = single_granted_file(root, relative)?;
    let name = entry.file_name();
    let name = name.as_encoded_bytes();
    if let Some(suffix) = name.strip_prefix(prefix)
        && matches!(suffix.first(), Some(b'#' | b'?'))
    {
        return Ok(gio::File::for_path(entry.path()));
    }
    // Reproduce exactly one decode on the *candidate*, never on the input
    // path. The result is used only for comparison, never as a path to open.
    let before_delimiter = name
        .split(|c| matches!(c, b'#' | b'?'))
        .next()
        .unwrap_or_default();
    if before_delimiter.contains(&b'%')
        && let Ok(text) = std::str::from_utf8(before_delimiter)
        && let Ok(bytes) = glib::Uri::unescape_bytes(text, Some("/"))
        && bytes.as_ref() == prefix
    {
        Ok(gio::File::for_path(entry.path()))
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The requested name does not match the granted file",
        ))
    }
}

// For a stray '%' GIO can leave the original URI intact with no native
// path. Only accept a byte-for-byte literal match, with no host or decoding.
fn resolve_malformed_uri(file: &gio::File, roots: &[String]) -> io::Result<gio::File> {
    let uri = file.uri();
    let Some(local) = uri.strip_prefix("file:") else {
        return Ok(file.clone());
    };
    let raw = local.strip_prefix("//").unwrap_or(local);
    if !raw.starts_with('/') || raw.starts_with("//") {
        return Ok(file.clone());
    }
    let path = Path::new(raw);
    if let Some((root, relative)) = document_path(path, roots)
        && let Some(name) = path.file_name().and_then(|name| name.to_str())
        && glib::Uri::unescape_bytes(name, None).is_err()
    {
        let candidate = single_granted_file(root, relative)?.path();
        if candidate.as_os_str() == path.as_os_str() {
            return Ok(gio::File::for_path(candidate));
        }
    }
    Err(io::ErrorKind::InvalidInput.into())
}

fn single_granted_file(root: &Path, relative: &Path) -> io::Result<fs::DirEntry> {
    let mut parts = relative.components();
    let Some(Component::Normal(id)) = parts.next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    // Never search a shared folder, follow a link or choose among siblings.
    let grant = root.join(id);
    if !matches!(parts.next(), None | Some(Component::Normal(_)))
        || parts.next().is_some()
        || !grant.symlink_metadata()?.is_dir()
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Filename recovery requires a single-file document grant",
        ));
    }
    let mut entries = fs::read_dir(grant)?;
    let entry = entries.next().ok_or(io::ErrorKind::NotFound)??;
    if entries.next().is_some() || !entry.file_type()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The document grant does not contain exactly one regular file",
        ));
    }
    Ok(entry)
}

/// Resolve independent file and directory portal grants through the host-path
/// xattr on the granted object or one of its document-portal ancestors.
pub(crate) fn get_file_location(file: &gio::File) -> gio::File {
    get_file_location_under(file, &document_roots())
}

/// Resolve a location against the supplied document portal mount points.
fn get_file_location_under(file: &gio::File, roots: &[String]) -> gio::File {
    let mut ancestor = Some(file.clone());
    while let Some(current) = ancestor {
        let Some(path) = current.path() else {
            break;
        };
        if document_path(&path, roots).is_none_or(|(_, tail)| tail.as_os_str().is_empty()) {
            break;
        }
        if let Some(original) = portal_host_path_in(&current, || {
            let parent = current.parent()?;
            let host = get_file_location_under(&parent, roots);
            (!parent.equal(&host)).then_some(host)
        }) {
            let host = gio::File::for_path(original);
            return current
                .relative_path(file)
                .map_or(host.clone(), |relative| {
                    host.resolve_relative_path(&relative)
                });
        }
        ancestor = current.parent();
    }
    file.clone()
}

/// GIO's escaping of an attribute. Existing keys were made from it.
fn escaped(path: &Path) -> String {
    let mut escaped = String::new();
    for &byte in path.as_os_str().as_encoded_bytes() {
        if (b' '..=b'~').contains(&byte) && byte != b'\\' {
            escaped.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(escaped, "\\x{byte:02x}").unwrap();
        }
    }
    escaped
}

/// A real host path in the form that identities inside Flatpak are made of.
pub(crate) fn host_form(path: &Path, flatpak: bool) -> PathBuf {
    if flatpak {
        escaped(path).into()
    } else {
        path.to_owned()
    }
}

/// The key of a file or folder at this host path, whether or not it is there.
pub(crate) fn key_on_host(path: &Path, flatpak: bool) -> String {
    if flatpak {
        path_checksum(&host_form(path, flatpak))
    } else {
        identity_checksum(&gio::File::for_path(path).uri())
    }
}

/// The host paths of folders from their access URIs. For a document grant this
/// is the path at the time of the grant, even if the folder has moved since.
pub(crate) fn host_paths(uris: &[&str]) -> Vec<Option<PathBuf>> {
    host_paths_with(uris, &document_roots(), granted_paths)
}

fn host_paths_with(
    uris: &[&str],
    roots: &[String],
    granted: impl FnOnce(Vec<String>) -> HashMap<String, PathBuf>,
) -> Vec<Option<PathBuf>> {
    // `ID/Name` is the granted folder itself.
    let document = |path: &Path| {
        let mut parts = document_path(path, roots)?.1.components();
        let id = parts.next()?.as_os_str().to_str()?.to_owned();
        Some((id, parts.skip(1).collect::<PathBuf>()))
    };
    let paths: Vec<_> = uris.iter().map(|u| gio::File::for_uri(u).path()).collect();
    let documents = paths.iter().flatten().filter_map(|path| document(path));
    let ids: Vec<_> = documents.map(|(id, _)| id).collect();
    let granted = if ids.is_empty() {
        HashMap::new()
    } else {
        granted(ids)
    };
    let resolve = |path: PathBuf| match document(&path) {
        Some((id, below)) => {
            let mut path = granted.get(&id)?.clone();
            path.extend(&below);
            Some(path)
        }
        None => Some(path),
    };
    paths.into_iter().map(|path| resolve(path?)).collect()
}

/// Asks the portal's own list. The attribute on a grant is gone together with
/// the folder. Documents that the portal has forgotten are missing.
fn granted_paths(ids: Vec<String>) -> HashMap<String, PathBuf> {
    match gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
        Ok(bus) => granted_paths_on(&bus, Some("org.freedesktop.portal.Documents"), ids),
        Err(_) => HashMap::new(),
    }
}

fn granted_paths_on(
    bus: &gio::DBusConnection,
    portal: Option<&str>,
    ids: Vec<String>,
) -> HashMap<String, PathBuf> {
    let answer = bus.call_sync(
        portal,
        "/org/freedesktop/portal/documents",
        "org.freedesktop.portal.Documents",
        "GetHostPaths",
        Some(&(ids,).to_variant()),
        glib::VariantTy::new("(a{say})").ok(),
        gio::DBusCallFlags::NONE,
        2_000,
        gio::Cancellable::NONE,
    );
    let paths = match answer {
        Ok(answer) => answer.child_value(0).get::<HashMap<String, Vec<u8>>>(),
        Err(error) => {
            // The message could hold a path. Its D-Bus name can't.
            static LOGGED: std::sync::Once = std::sync::Once::new();
            let name = gio::DBusError::remote_error(&error);
            let name = name.as_deref().unwrap_or("no answer").to_owned();
            LOGGED.call_once(|| eprintln!("No earlier folders from the document portal: {name}"));
            None
        }
    };
    let paths = paths.unwrap_or_default().into_iter();
    paths
        .map(|(id, mut path)| {
            path.truncate(path.iter().position(|b| *b == 0).unwrap_or(path.len()));
            (id, OsString::from_vec(path).into())
        })
        .collect()
}

/// The portal may report any of a regular file's hard links, even one in
/// another folder. Its parent identifies the directory entry for both single
/// and folder grants. Keep following symlinks and other portal aliases as before.
fn portal_host_path_in(
    file: &gio::File,
    host_folder: impl FnOnce() -> Option<gio::File>,
) -> Option<PathBuf> {
    let info = file
        .query_info(
            "xattr::document-portal.host-path,standard::type,standard::is-symlink,unix::nlink",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()?;
    let reported = info.attribute_as_string("xattr::document-portal.host-path")?;
    if info.file_type() == gio::FileType::Regular
        && !info.is_symlink()
        && info.attribute_uint32("unix::nlink") > 1
        && let Some(name) = file.basename()
        && let Some(folder) = host_folder()
    {
        return folder.child(escaped(&name)).path();
    }
    Some(PathBuf::from(reported.as_str()))
}

/// Identity keys for `episodes`, which are direct children of `folder`. Outside
/// Flatpak each key is the per-file identity. Under Flatpak, a folder that
/// resolves through the document portal is resolved once, and each episode is
/// keyed by `resolve_episode_keys`. A folder that does not resolve uses the
/// per-file identity.
pub(crate) fn episode_keys(folder: &gio::File, episodes: &[gio::File]) -> Vec<String> {
    episode_keys_for(folder, episodes, std::env::var_os("FLATPAK_ID").is_some())
}

/// `episode_keys` with the Flatpak flag passed in, so the host branch can be
/// tested without changing the process environment.
fn episode_keys_for(folder: &gio::File, episodes: &[gio::File], flatpak: bool) -> Vec<String> {
    if !flatpak {
        return episodes
            .iter()
            .map(|episode| identity_checksum(&episode.uri()))
            .collect();
    }
    let host_folder = get_file_location(folder);
    if host_folder.path() == folder.path() {
        return episodes
            .iter()
            .map(|episode| file_hash_identifier_with(&episode.uri(), true))
            .collect();
    }
    // Each query is a round trip to the portal, which answers several at once.
    // Ask about every file all the same. The portal reports no path for one
    // that it knew under another name, so its key can differ from its siblings'.
    in_parallel(episodes, |episodes| {
        resolve_episode_keys(&host_folder, episodes, |episode| {
            portal_host_path_in(episode, || Some(host_folder.clone()))
        })
    })
}

/// `work` on the whole slice, in order, split over a few threads.
fn in_parallel<T: Send>(
    episodes: &[gio::File],
    work: impl Fn(&[gio::File]) -> Vec<T> + Sync,
) -> Vec<T> {
    const THREADS: usize = 4;
    // A thread costs about as much as one query.
    const MIN_SHARE: usize = 4;
    let share = episodes.len().div_ceil(THREADS).max(MIN_SHARE);
    let (own, rest) = episodes.split_at(share.min(episodes.len()));
    std::thread::scope(|scope| {
        let work = &work;
        let helpers: Vec<_> = rest
            .chunks(share)
            .map(|part| {
                let helper = std::thread::Builder::new()
                    .name("episode-keys".into())
                    .spawn_scoped(scope, move || work(part));
                (part, helper)
            })
            .collect();
        let mut all = work(own);
        for (part, helper) in helpers {
            let done = match helper.map(|helper| helper.join()) {
                Ok(Ok(done)) => done,
                Ok(Err(panic)) => std::panic::resume_unwind(panic),
                Err(_) => work(part),
            };
            all.extend(done);
        }
        all
    })
}

/// Use the same host path as the per-file lookup. If the portal supplies
/// no file attribute, fall back to the resolved folder and child name.
fn resolve_episode_keys(
    host_folder: &gio::File,
    episodes: &[gio::File],
    host_path_of: impl Fn(&gio::File) -> Option<PathBuf>,
) -> Vec<String> {
    episodes
        .iter()
        .map(|episode| {
            let host_episode = match host_path_of(episode) {
                // Same resolution as `get_file_location` for an entry with its own xattr.
                Some(value) => gio::File::for_path(value),
                None => match episode.basename() {
                    Some(name) => host_folder.child(name),
                    None => return file_hash_identifier(&episode.uri()),
                },
            };
            match host_episode.path() {
                Some(path) => path_checksum(&path),
                None => file_hash_identifier(&episode.uri()),
            }
        })
        .collect()
}
