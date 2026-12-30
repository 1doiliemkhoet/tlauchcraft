use super::error::{DedicatedServerError, Result};
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkMode {
    LocalOnly,
    TrustedLan { bind: Ipv4Addr },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkProfile {
    pub bind: Ipv4Addr,
    pub port: u16,
    pub mode: NetworkMode,
}

impl Default for NetworkProfile {
    fn default() -> Self {
        Self {
            bind: Ipv4Addr::LOCALHOST,
            port: 25565,
            mode: NetworkMode::LocalOnly,
        }
    }
}

pub fn validate_trusted_lan_bind(bind: Ipv4Addr) -> Result<()> {
    // Trusted LAN may bind a specific RFC1918 interface or 0.0.0.0
    // to listen on all interfaces (including Radmin VPN). Reject loopback,
    // link-local, multicast, broadcast and public addresses.
    if (!bind.is_unspecified() && !bind.is_private()) || bind.is_loopback() {
        return Err(DedicatedServerError::UnsafeNetworkBind(format!(
            "{bind} is not a concrete RFC1918 LAN address"
        )));
    }
    Ok(())
}

impl NetworkProfile {
    pub fn local_only() -> Self {
        Self::default()
    }
    pub fn trusted_lan(bind: Ipv4Addr, port: u16) -> Result<Self> {
        validate_trusted_lan_bind(bind)?;
        if port == 0 {
            return Err(DedicatedServerError::UnsafeNetworkBind(
                "port 0 is not allowed".into(),
            ));
        }
        Ok(Self {
            bind,
            port,
            mode: NetworkMode::TrustedLan { bind },
        })
    }
    pub fn validate(&self) -> Result<()> {
        if self.port == 0 {
            return Err(DedicatedServerError::UnsafeNetworkBind(
                "port 0 is not allowed".into(),
            ));
        }
        match self.mode {
            NetworkMode::LocalOnly if self.bind == Ipv4Addr::LOCALHOST => Ok(()),
            NetworkMode::TrustedLan { bind } if bind == self.bind => {
                validate_trusted_lan_bind(bind)
            }
            _ => Err(DedicatedServerError::UnsafeNetworkBind(
                "bind/mode mismatch".into(),
            )),
        }
    }
}

/// Uses tl-core's canonical offline UUID implementation; no local MD5/v3 copy exists here.
pub fn expected_offline_server_uuid(username: &str) -> Result<String> {
    tl_core::identity::vanilla_offline_server_uuid(username)
        .map(|uuid| uuid.to_string())
        .map_err(|e| DedicatedServerError::InvalidConfiguration(e.to_string()))
}

/// Returns true only when the supplied offline UUID matches tl-core's canonical identity.
pub fn offline_server_uuid_matches(username: &str, supplied: &str) -> bool {
    expected_offline_server_uuid(username)
        .is_ok_and(|expected| expected.eq_ignore_ascii_case(supplied))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_only_is_loopback_by_default() {
        let p = NetworkProfile::default();
        assert_eq!(p.bind, Ipv4Addr::LOCALHOST);
        assert_eq!(p.port, 25565);
        assert!(p.validate().is_ok());
    }
    #[test]
    fn offline_identity_helper_uses_tl_core_canonical_uuid() {
        let expected = tl_core::identity::vanilla_offline_server_uuid("Notch")
            .unwrap()
            .to_string();
        assert_eq!(expected_offline_server_uuid("Notch").unwrap(), expected);
        assert!(offline_server_uuid_matches("Notch", &expected));
        assert!(!offline_server_uuid_matches(
            "Notch",
            "00000000-0000-0000-0000-000000000000"
        ));
        assert!(!offline_server_uuid_matches("notch", &expected));
    }
    #[test]
    fn trusted_lan_accepts_only_specific_private_ipv4() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.5",
            "172.31.255.254",
            "192.168.1.10",
        ] {
            assert!(NetworkProfile::trusted_lan(ip.parse().unwrap(), 25565).is_ok());
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "127.0.0.1",
            "169.254.1.2",
            "224.0.0.1",
        ] {
            assert!(
                NetworkProfile::trusted_lan(ip.parse().unwrap(), 25565).is_err(),
                "{ip}"
            );
        }
    }
}
