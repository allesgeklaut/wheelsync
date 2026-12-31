//! Opt-in password storage in the system keyring (Secret Service).
use crate::config::{Audiobookshelf, Server, Storyteller};
use anyhow::{anyhow, Result};
use keyring::{Entry, Error};

const SERVICE: &str = "wheelsync";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Secret {
    Navidrome,
    Ssh,
}

/// `None` for an SSH password when no SSH machine is configured.
fn account(which: Secret, server: &Server) -> Option<String> {
    let ssh_port = server.ssh_port.unwrap_or(22);
    match which {
        Secret::Navidrome => {
            let base = format!("navidrome:{}@{}:{}", server.username, server.host, server.port);
            // Behind a tunnel `host` is usually 127.0.0.1, so name the SSH machine too.
            Some(match &server.ssh_host {
                Some(via) => format!("{base} via {via}:{ssh_port}"),
                None => base,
            })
        }
        Secret::Ssh => server.ssh_host.as_ref().map(|host| {
            format!("ssh:{}@{host}:{ssh_port}", server.ssh_user.as_deref().unwrap_or(""))
        }),
    }
}

/// The Audiobookshelf secret: the user's password, or an API key when no user name is
/// configured. The two are stored apart, and apart from every `Secret`.
fn audiobookshelf_account(server: &Server, abs: &Audiobookshelf) -> String {
    let address = format!("{}:{}", abs.host(server), abs.port);
    let base = match &abs.username {
        Some(user) => format!("audiobookshelf:{user}@{address}"),
        None => format!("audiobookshelf-api-key:{address}"),
    };
    match &server.ssh_host {
        Some(via) => format!("{base} via {via}:{}", server.ssh_port.unwrap_or(22)),
        None => base,
    }
}

fn storyteller_account(server: &Server, st: &Storyteller) -> String {
    let (host, port) = st.target(server);
    let scheme = if server.https { "https" } else { "http" };
    let base = format!("storyteller:{}@{scheme}://{host}:{port}", st.username);
    match &server.ssh_host {
        Some(via) => format!("{base} via {via}:{}", server.ssh_port.unwrap_or(22)),
        None => base,
    }
}

pub fn load_storyteller(server: &Server, st: &Storyteller) -> Result<Option<String>> {
    read(&storyteller_account(server, st))
}

pub fn store_storyteller(server: &Server, st: &Storyteller, password: &str) -> Result<()> {
    write(&storyteller_account(server, st), password)
}

pub fn forget_storyteller(server: &Server, st: &Storyteller) -> Result<()> {
    delete(&storyteller_account(server, st))
}

/// Only the `Display` text is kept: some keyring errors carry secret bytes in `Debug`.
fn failed(action: &str, error: Error) -> anyhow::Error {
    anyhow!("cannot {action} the system keyring: {error}")
}

fn entry(account: &str) -> Result<Entry> {
    Entry::new(SERVICE, account).map_err(|e| failed("open", e))
}

/// `Ok(None)` if nothing is stored. `Err` if the keyring is unavailable or locked.
pub fn load(which: Secret, server: &Server) -> Result<Option<String>> {
    match account(which, server) {
        Some(account) => read(&account),
        None => Ok(None),
    }
}

pub fn store(which: Secret, server: &Server, password: &str) -> Result<()> {
    let account = account(which, server)
        .ok_or_else(|| anyhow!("no SSH machine is configured, so there is no SSH password to store"))?;
    write(&account, password)
}

/// Not an error if nothing was stored.
pub fn forget(which: Secret, server: &Server) -> Result<()> {
    match account(which, server) {
        Some(account) => delete(&account),
        None => Ok(()),
    }
}

/// Like `load`, for the Audiobookshelf password or API key.
pub fn load_audiobookshelf(server: &Server, abs: &Audiobookshelf) -> Result<Option<String>> {
    read(&audiobookshelf_account(server, abs))
}

pub fn store_audiobookshelf(server: &Server, abs: &Audiobookshelf, secret: &str) -> Result<()> {
    write(&audiobookshelf_account(server, abs), secret)
}

/// Not an error if nothing was stored.
pub fn forget_audiobookshelf(server: &Server, abs: &Audiobookshelf) -> Result<()> {
    delete(&audiobookshelf_account(server, abs))
}

fn read(account: &str) -> Result<Option<String>> {
    match entry(account)?.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(Error::NoEntry) => Ok(None),
        Err(e) => Err(failed("read from", e)),
    }
}

fn write(account: &str, secret: &str) -> Result<()> {
    entry(account)?
        .set_password(secret)
        .map_err(|e| failed("write to", e))
}

fn delete(account: &str) -> Result<()> {
    match entry(account)?.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(e) => Err(failed("delete from", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_never_collide() {
        let mut server = Server {
            ssh_host: Some("box".into()),
            ssh_user: Some("alice".into()),
            ssh_port: None,
            host: "127.0.0.1".into(),
            port: 4533,
            https: false,
            username: "alice".into(),
        };
        // Even with everything else equal to the music server's settings.
        let mut abs = Audiobookshelf {
            port: 4533,
            host: None,
            username: Some("alice".into()),
            episodes: 5,
            podcasts: Vec::new(),
        };
        for ssh in [Some("box".to_string()), None] {
            server.ssh_host = ssh;
            let password = audiobookshelf_account(&server, &abs);
            abs.username = None;
            let key = audiobookshelf_account(&server, &abs);
            abs.username = Some("alice".into());
            let mut all = vec![password, key];
            all.extend(account(Secret::Navidrome, &server));
            all.extend(account(Secret::Ssh, &server));
            let count = all.len();
            all.sort();
            all.dedup();
            assert_eq!(all.len(), count, "{all:?}");
        }
    }
}
