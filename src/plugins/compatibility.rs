//! Offline package checks. Never instantiate guests or run database migrations.

use super::{PluginInstallations, check_package_identity};
use plugin_host::{PluginPackageError, ValidatedPluginPackage};
use rusqlite::{Connection, OpenFlags};
use std::{fs, io, path::Path};

pub(crate) fn check(database: &Path, installation_file: Option<&Path>) -> Vec<String> {
    let mut issues = Vec::new();
    if let Some(path) = installation_file {
        match PluginInstallations::from_path(path) {
            Ok(declarations) => {
                for item in declarations.wasm {
                    if let Err(reason) = inspect(&item.resolved_package(path)) {
                        issues.push(format!(
                            "declared {:?} (enabled={}): {reason}",
                            item.instance_id, item.enabled
                        ));
                    }
                }
            }
            Err(error) => issues.push(format!("declaration file: {error}")),
        }
    }
    if let Err(error) = check_registry(database, &mut issues) {
        issues.push(format!("managed registry: {error}"));
    }
    issues
}

fn missing(path: &Path) -> io::Result<bool> {
    if path.try_exists()? {
        return Ok(false);
    }
    if !path.parent().is_some_and(Path::is_dir)
        && path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "ambiguous registry path with missing parent",
        ));
    }
    Ok(true)
}

fn missing_registry(database: &Path) -> io::Result<bool> {
    // SQLite resolves file: URIs itself. Never skip one based on its literal filename.
    if !database
        .as_os_str()
        .as_encoded_bytes()
        .starts_with(b"file:")
        && missing(database)?
    {
        return Ok(true);
    }
    if let Some(uri) = database.to_str().and_then(|s| s.strip_prefix("file:")) {
        let uri = uri.split('#').next().unwrap_or_default();
        let (name, query) = uri.split_once('?').unwrap_or((uri, ""));
        let name = if name.starts_with("//localhost/") {
            &name["//localhost".len()..]
        } else if name.starts_with("///") {
            &name[2..]
        } else {
            name
        };
        // SQLite percent-decodes the filename but preserves literal '+'.
        let encoded = format!("path={}", name.replace('+', "%2B").replace('&', "%26"));
        let (_, name) = url::form_urlencoded::parse(encoded.as_bytes())
            .next()
            .expect("path parameter");
        // Only skip missing paths when SQLite would create an ordinary file.
        // Ambiguous filenames and custom VFS choices go through SQLite itself.
        if !name.starts_with("//")
            && !name.contains(['\0', '\u{fffd}'])
            && !name.is_empty()
            && name != ":memory:"
            && url::form_urlencoded::parse(query.as_bytes()).all(|(k, v)| {
                matches!(
                    (k.as_ref(), v.as_ref()),
                    ("mode", "rwc") | ("cache", "private" | "shared")
                )
            })
            && missing(Path::new(name.as_ref()))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_registry(
    database: &Path,
    issues: &mut Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if missing_registry(database)? {
        return Ok(());
    }
    let readonly = database
        .to_str()
        .filter(|s| s.starts_with("file:"))
        .and_then(|uri| {
            let (path, query) = uri.split('#').next()?.split_once('?')?;
            let parameters = query
                .split('&')
                .map(|part| {
                    if url::form_urlencoded::parse(part.as_bytes())
                        .any(|(k, v)| k == "mode" && matches!(v.as_ref(), "rw" | "rwc"))
                    {
                        "mode=ro"
                    } else {
                        part
                    }
                })
                .collect::<Vec<_>>()
                .join("&");
            Some(format!("{path}?{parameters}"))
        });
    let connection = Connection::open_with_flags(
        readonly.as_deref().map_or(database, Path::new),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    if !connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='plugin_installations' COLLATE NOCASE)", [], |row| {
        row.get::<_, bool>(0)
    })? {
        return Ok(());
    }
    // Legacy installations have name/description instead of metadata. Neither is needed here.
    let mut statement = connection.prepare(
        "SELECT instance_id, enabled, package_path, package_sha256, plugin_id, version
         FROM plugin_installations ORDER BY plugin_id, instance_id",
    )?;
    let mut entries = Vec::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let Ok(instance) = row.get::<_, String>(0) else {
            issues.push("managed registry: invalid instance ID".into());
            continue;
        };
        let (Ok(enabled), Ok(path), Ok(hash), Ok(id), Ok(version)) = (
            row.get::<_, bool>(1),
            row.get::<_, String>(2),
            row.get::<_, String>(3),
            row.get::<_, String>(4),
            row.get::<_, String>(5),
        ) else {
            issues.push(format!("managed {instance:?}: invalid registry entry"));
            continue;
        };
        entries.push((instance, enabled, path, hash, id, version));
    }
    drop(rows);
    drop(statement);
    drop(connection);
    for (instance, enabled, path, hash, id, version) in entries {
        let result = inspect(Path::new(&path)).and_then(|package| {
            check_package_identity(&package, &hash, &id, &version)
                .map_err(|error| error.to_string())
        });
        if let Err(reason) = result {
            issues.push(format!(
                "managed {instance:?} (enabled={enabled}): {reason}"
            ));
        }
    }
    Ok(())
}

fn inspect(path: &Path) -> Result<ValidatedPluginPackage, String> {
    match fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => return Err("package is not a regular file".into()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err("package missing".into());
        }
        Err(error) => return Err(format!("package metadata I/O error: {:?}", error.kind())),
    }
    ValidatedPluginPackage::from_path(path).map_err(|error| match error {
        PluginPackageError::IncompatibleProtocol { required, host } => {
            format!("requires BPP {required:?}, host provides {host}")
        }
        PluginPackageError::FeatureRequiresProtocol(minimum) => {
            format!("protocol range must exclude versions before BPP {minimum}")
        }
        PluginPackageError::Io(error) => format!("package read I/O error: {:?}", error.kind()),
        _ => "invalid package".into(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn preflight_distinguishes_metadata_errors_from_invalid_archives() {
        let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&directory).unwrap();
        let path = directory.join("loop.bkm-plugin");
        std::os::unix::fs::symlink(&path, &path).unwrap();
        assert!(inspect(&path).err().unwrap().contains("metadata I/O error"));
        fs::remove_file(&path).unwrap();
        fs::write(&path, "invalid archive").unwrap();
        assert_eq!(inspect(&path).err().unwrap(), "invalid package");
        assert_eq!(
            inspect(&directory).err().unwrap(),
            "package is not a regular file"
        );
        fs::remove_dir_all(directory).unwrap();
    }
}
