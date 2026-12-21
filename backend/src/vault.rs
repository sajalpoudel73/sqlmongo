use std::fs;
use std::path::PathBuf;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SERVICE: &str = "sqlmongo.connections";

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn set_secret(id: &str, secret: &str) -> Result<()> {
    keyring::Entry::new(SERVICE, id)?.set_password(secret)?;
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn set_secret(_id: &str, _secret: &str) -> Result<()> {
    Err(anyhow!(
        "The secure connection vault is not supported on this platform"
    ))
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn get_secret(id: &str) -> Result<String> {
    Ok(keyring::Entry::new(SERVICE, id)?.get_password()?)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn get_secret(_id: &str) -> Result<String> {
    Err(anyhow!(
        "The secure connection vault is not supported on this platform"
    ))
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn delete_secret(id: &str) -> Result<()> {
    keyring::Entry::new(SERVICE, id)?.delete_credential()?;
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn delete_secret(_id: &str) -> Result<()> {
    Err(anyhow!(
        "The secure connection vault is not supported on this platform"
    ))
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SavedConnection {
    pub id: String,
    pub name: String,
    pub database: Option<String>,
}

fn root() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    let path = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("The Windows roaming application-data directory is unavailable"))?
        .join("sqlmongo");

    #[cfg(target_os = "macos")]
    let path = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("The home directory is unavailable"))?
        .join("Library")
        .join("Application Support")
        .join("sqlmongo");

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let path = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| anyhow!("The user configuration directory is unavailable"))?
        .join("sqlmongo");

    Ok(path)
}

fn manifest_path() -> Result<PathBuf> {
    Ok(root()?.join("connections.json"))
}

fn read_manifest() -> Result<Vec<SavedConnection>> {
    let path = manifest_path()?;
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn write_manifest(connections: &[SavedConnection]) -> Result<()> {
    let path = manifest_path()?;
    fs::create_dir_all(root()?)?;
    fs::write(path, serde_json::to_vec_pretty(connections)?)?;
    Ok(())
}

pub fn list() -> Result<Vec<SavedConnection>> {
    read_manifest()
}

pub fn save(name: &str, uri: &str, database: Option<String>) -> Result<SavedConnection> {
    let name = name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err(anyhow!("Connection name must contain 1 to 80 characters"));
    }

    let mut connections = read_manifest()?;
    let connection = SavedConnection {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        database,
    };
    set_secret(&connection.id, uri)?;
    connections.push(connection.clone());
    if let Err(error) = write_manifest(&connections) {
        let _ = delete_secret(&connection.id);
        return Err(error);
    }
    Ok(connection)
}

pub fn get(id: &str) -> Result<(SavedConnection, String)> {
    let connection = read_manifest()?
        .into_iter()
        .find(|connection| connection.id == id)
        .ok_or_else(|| anyhow!("Saved connection was not found"))?;
    let uri = get_secret(id)?;
    Ok((connection, uri))
}

pub fn delete(id: &str) -> Result<()> {
    let mut connections = read_manifest()?;
    if !connections.iter().any(|connection| connection.id == id) {
        return Err(anyhow!("Saved connection was not found"));
    }
    delete_secret(id)?;
    connections.retain(|connection| connection.id != id);
    write_manifest(&connections)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::{delete, get, save};

    #[test]
    fn saved_secrets_can_be_retrieved_and_deleted() {
        let saved = save(
            "vault-test",
            "mongodb://vault-user:vault-secret@localhost/test",
            Some("test".into()),
        )
        .expect("save credential");
        let (listed, uri) = get(&saved.id).expect("retrieve credential");
        assert_eq!(listed.id, saved.id);
        assert_eq!(uri, "mongodb://vault-user:vault-secret@localhost/test");
        delete(&saved.id).expect("delete credential");
    }
}
