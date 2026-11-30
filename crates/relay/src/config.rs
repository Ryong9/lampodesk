//! The relay's configuration file.

use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::limits::Rate;
use crate::policy::Network;

#[cfg(windows)]
mod windows;

/// The shortest password an account may have. An account is all that stands between the
/// internet and the use of this server's bandwidth.
pub const MIN_PASSWORD_CHARS: usize = 16;

/// Text that is not printed: a configuration written to a log is otherwise a secret given away.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Secret {
    fn from(text: &str) -> Self {
        Self(text.to_owned())
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.is_empty() { "(none)" } else { "(not shown)" })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where the server listens for clients (UDP).
    pub listen: SocketAddr,
    /// The address clients and peers reach this server at. Relays are announced under it.
    pub public_ip: Option<IpAddr>,
    /// The local address relay sockets are opened on.
    pub relay_bind_ip: IpAddr,
    /// The ports relay sockets are opened on, first and last.
    pub relay_ports: (u16, u16),
    pub realm: String,
    /// Relays open at once. A relayed session uses two, one for each end.
    pub max_allocations: u64,
    /// Relays one address may have open at once. Everybody behind one office's router is one
    /// address.
    pub max_allocations_per_ip: u64,
    /// What one relay may carry each way, in kilobits a second.
    pub max_kbps_per_allocation: u64,
    /// What all relays together may carry, in kilobits a second. Zero for no bound but the
    /// line's.
    pub max_total_kbps: u64,
    /// Requests answered: each second, and at once.
    pub request_rate: (f64, f64),
    /// The same, from one address.
    pub request_rate_per_ip: (f64, f64),
    /// Relay to private and loopback addresses too. Off for a server on the internet.
    pub allow_private_peers: bool,
    /// Addresses no relay deals with, whatever else is allowed: `203.0.113.0/24`, or one
    /// address. For the server's other public addresses, and its neighbours'.
    pub denied_peers: Vec<String>,
    /// Accounts that do not expire.
    pub users: Vec<User>,
    /// The secret behind accounts that expire: the user name is the time the account ends,
    /// and the password is worked out from the name and this.
    #[serde(skip_serializing_if = "Secret::is_empty")]
    pub shared_secret: Secret,
}

// No `Debug` of the password: a configuration printed in a log is a password given away.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    pub password: String,
}

impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User").field("name", &self.name).finish_non_exhaustive()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:3478".parse().expect("an address"),
            public_ip: None,
            relay_bind_ip: IpAddr::from([0, 0, 0, 0]),
            relay_ports: (49152, 65535),
            realm: "lampodesk".into(),
            max_allocations: 200,
            max_allocations_per_ip: 100,
            max_kbps_per_allocation: 40_000,
            max_total_kbps: 0,
            request_rate: (50.0, 500.0),
            request_rate_per_ip: (10.0, 60.0),
            allow_private_peers: false,
            denied_peers: Vec::new(),
            users: Vec::new(),
            shared_secret: Secret::default(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        // The library's own message quotes the line it stumbled on, and that may be a password.
        let config: Self = toml::from_str(&text).map_err(|e| {
            let line = e.span().map(|span| text[..span.start.min(text.len())].matches('\n').count() + 1);
            match line {
                Some(line) => anyhow::anyhow!("{}: line {line}: {}", path.display(), e.message()),
                None => anyhow::anyhow!("{}: {}", path.display(), e.message()),
            }
        })?;
        config.validate().with_context(|| format!("{} cannot be used", path.display()))?;
        Ok(config)
    }

    /// Writes a new configuration where only its owner reads it. Refuses to replace one.
    pub fn create(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("writing the configuration")?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        #[cfg(windows)]
        let file = windows::create_private(path);
        #[cfg(not(windows))]
        let file = {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(path)
        };
        let mut file = file.with_context(|| {
            format!("creating {} (a file that is already there is left as it is)", path.display())
        })?;
        file.write_all(text.as_bytes()).with_context(|| format!("writing {}", path.display()))
    }

    pub fn public_ip(&self) -> Result<IpAddr> {
        self.public_ip.context("public_ip is not set: the address clients reach this server at")
    }

    pub fn request_rate(&self) -> Rate {
        Rate { per_second: self.request_rate.0, burst: self.request_rate.1 }
    }

    pub fn request_rate_per_ip(&self) -> Rate {
        Rate { per_second: self.request_rate_per_ip.0, burst: self.request_rate_per_ip.1 }
    }

    pub fn denied_peers(&self) -> Result<Vec<Network>> {
        self.denied_peers.iter().map(|text| text.parse::<Network>().map_err(|e| anyhow::anyhow!("denied_peers: {e}"))).collect()
    }

    /// What one address may have open: never more than there are relays.
    pub fn max_allocations_per_ip(&self) -> u64 {
        self.max_allocations_per_ip.min(self.max_allocations)
    }

    pub fn validate(&self) -> Result<()> {
        let public_ip = self.public_ip()?;
        if public_ip.is_unspecified() || public_ip.is_multicast() {
            bail!("public_ip has to be an address clients can send to");
        }
        // Not tried, so not offered: the address families of client, relay and peer would all
        // have to agree, and nothing here has been run that way.
        if !public_ip.is_ipv4() || !self.relay_bind_ip.is_ipv4() || !self.listen.is_ipv4() {
            bail!("public_ip, relay_bind_ip and listen have to be IPv4 addresses: IPv6 is not supported yet");
        }
        if self.listen.port() == 0 {
            bail!("listen needs a fixed UDP port between 1 and 65535");
        }
        let (first, last) = self.relay_ports;
        if first == 0 || last < first {
            bail!("relay_ports has to be a range of ports, first and last, like [49152, 65535]");
        }
        if (first..=last).contains(&self.listen.port()) {
            bail!("the port the server listens on ({}) is inside relay_ports", self.listen.port());
        }
        if self.realm.is_empty() || self.realm.len() > 64 || !self.realm.bytes().all(|b| b.is_ascii_graphic()) {
            bail!("realm has to be a short name without spaces");
        }
        if self.max_allocations == 0 || self.max_allocations > u64::from(last - first) + 1 {
            bail!("max_allocations has to be at least 1 and at most the number of relay_ports ({})", u64::from(last - first) + 1);
        }
        if self.max_allocations_per_ip == 0 {
            bail!("max_allocations_per_ip has to be at least 1");
        }
        if self.max_kbps_per_allocation < 100 {
            bail!("max_kbps_per_allocation below 100 would not carry a picture");
        }
        if self.max_total_kbps != 0 && self.max_total_kbps < self.max_kbps_per_allocation {
            bail!("max_total_kbps has to be at least max_kbps_per_allocation, or 0 for no bound");
        }
        self.denied_peers()?;
        for (name, (per_second, burst)) in [("request_rate", self.request_rate), ("request_rate_per_ip", self.request_rate_per_ip)] {
            let ok = per_second.is_finite() && burst.is_finite() && per_second > 0.0 && burst >= 1.0;
            if !ok {
                bail!("{name} has to be two positive numbers: requests a second, and requests at once");
            }
        }
        if self.users.is_empty() && self.shared_secret.is_empty() {
            bail!("no account: without one in `users` or a `shared_secret`, nobody could use this server");
        }
        let mut names = std::collections::HashSet::new();
        for user in &self.users {
            let name_ok = !user.name.is_empty() && user.name.len() <= 128 && user.name.bytes().all(|b| b.is_ascii_graphic() && b != b':');
            if !name_ok {
                bail!("an account's name has to be plain text without spaces or colons");
            }
            // A name made of digits alone is how an account that expires is told apart.
            if user.name.bytes().all(|b| b.is_ascii_digit()) {
                bail!("an account's name may not be a number: numbers are the names of accounts that expire");
            }
            if !names.insert(user.name.as_str()) {
                bail!("the account {} is there twice", user.name);
            }
            if user.password.chars().count() < MIN_PASSWORD_CHARS {
                bail!("the password of account {} is shorter than {MIN_PASSWORD_CHARS} characters", user.name);
            }
        }
        if !self.shared_secret.is_empty() && self.shared_secret.reveal().chars().count() < MIN_PASSWORD_CHARS {
            bail!("shared_secret is shorter than {MIN_PASSWORD_CHARS} characters");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> Config {
        Config {
            public_ip: Some("203.0.113.9".parse().unwrap()),
            users: vec![User { name: "lampodesk".into(), password: "a-password-of-enough-length".into() }],
            ..Config::default()
        }
    }

    #[test]
    fn the_defaults_with_an_address_and_an_account_are_a_configuration() {
        good().validate().unwrap();
        // Written and read back, it is the same configuration.
        let text = toml::to_string_pretty(&good()).unwrap();
        let read: Config = toml::from_str(&text).unwrap();
        read.validate().unwrap();
        assert_eq!(read.relay_ports, (49152, 65535));
        assert_eq!(read.users[0].password, good().users[0].password);
        // Printed for debugging, an account says who and not what, and the secret is not there.
        let mut with_secret = good();
        with_secret.shared_secret = "a-shared-secret-of-enough-length".into();
        let printed = format!("{with_secret:?}");
        assert!(!printed.contains("a-password-of-enough-length") && !printed.contains("a-shared-secret"), "{printed}");
        // Written to its file, the secret is there.
        let text = toml::to_string_pretty(&with_secret).unwrap();
        let read: Config = toml::from_str(&text).unwrap();
        assert_eq!(read.shared_secret.reveal(), "a-shared-secret-of-enough-length");
        // A configuration made before a setting existed has that setting as it would be new.
        let old: Config = toml::from_str("public_ip = \"203.0.113.9\"\nmax_allocations = 20\n").unwrap();
        assert_eq!((old.max_allocations_per_ip, old.max_allocations_per_ip()), (100, 20), "one address never has more than there are");
    }

    #[test]
    fn what_cannot_work_is_refused_with_what_is_wrong() {
        let wrong = |change: fn(&mut Config), says: &str| {
            let mut config = good();
            change(&mut config);
            let error = format!("{:#}", config.validate().unwrap_err());
            assert!(error.contains(says), "{error}");
        };
        wrong(|c| c.public_ip = None, "public_ip");
        wrong(|c| c.listen.set_port(0), "fixed UDP port");
        wrong(|c| c.public_ip = Some("0.0.0.0".parse().unwrap()), "public_ip");
        wrong(|c| c.relay_bind_ip = "::".parse().unwrap(), "IPv6");
        wrong(|c| c.public_ip = Some("2001:db8::9".parse().unwrap()), "IPv6");
        wrong(|c| c.listen = "[::]:3478".parse().unwrap(), "IPv6");
        wrong(|c| c.max_allocations_per_ip = 0, "max_allocations_per_ip");
        wrong(|c| c.max_total_kbps = 1000, "max_total_kbps");
        wrong(|c| c.denied_peers = vec!["10.0.0.0/40".into()], "denied_peers");
        wrong(|c| c.relay_ports = (50000, 49000), "relay_ports");
        wrong(|c| c.relay_ports = (3000, 4000), "inside relay_ports");
        wrong(|c| c.max_allocations = 0, "max_allocations");
        wrong(|c| c.relay_ports = (50000, 50009), "max_allocations");
        wrong(|c| c.max_kbps_per_allocation = 10, "max_kbps_per_allocation");
        wrong(|c| c.request_rate = (0.0, 10.0), "request_rate");
        wrong(|c| c.request_rate_per_ip = (1.0, f64::NAN), "request_rate_per_ip");
        wrong(|c| c.users.clear(), "no account");
        wrong(|c| c.users[0].password = "short".into(), "shorter than");
        wrong(|c| c.users[0].name = "1700000000".into(), "may not be a number");
        wrong(|c| c.users[0].name = "two words".into(), "plain text");
        wrong(|c| c.users.push(c.users[0].clone()), "twice");
        wrong(|c| c.shared_secret = "short".into(), "shared_secret");
        wrong(|c| c.realm = String::new(), "realm");
    }

    #[test]
    fn a_configuration_file_is_made_once_and_is_its_owners() {
        let dir = std::env::temp_dir().join(format!("lampodesk-relay-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("relay.toml");
        good().create(&path).unwrap();
        assert!(good().create(&path).is_err(), "one that is there is not replaced");
        Config::load(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A word the file should not have is named, and a password on the same line is not.
        std::fs::write(&path, "public_ip = \"203.0.113.9\"\nlisten = 5\nshared_secret = \"do-not-print-this-secret\"\n").unwrap();
        let error = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(error.contains("line 2") && !error.contains("do-not-print"), "{error}");
        std::fs::write(&path, "public_ip = \"203.0.113.9\"\nno_such_setting = true\n").unwrap();
        assert!(Config::load(&path).is_err(), "a setting that does not exist is a mistake, not something to pass over");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
