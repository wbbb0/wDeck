use super::Network;
use crate::{target::Mac, ResolveError};
use serde::Deserialize;
use std::{collections::BTreeMap, net::Ipv4Addr};

/// Runtime evidence tied to a single NM primary activation. A missing
/// neighbor table means the system read failed, not an empty cache.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct Local {
    pub interface: String,
    pub index: u32,
    pub addresses: Vec<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    #[serde(default, deserialize_with = "records")]
    neighbors: Option<Records>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Records {
    rows: Vec<Neighbor>,
    addresses: BTreeMap<Mac, Result<Ipv4Addr, ResolveError>>,
}

fn records<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Records>, D::Error> {
    let Some(rows) = Option::<Vec<Neighbor>>::deserialize(input)? else {
        return Ok(None);
    };
    let mut addresses = BTreeMap::new();
    for row in &rows {
        let Some(mac) = &row.mac else { continue };
        let address = addresses
            .entry(mac.clone())
            .or_insert(Err(ResolveError::ExpiredMac));
        if row.valid {
            *address = match *address {
                Err(ResolveError::ExpiredMac) => Ok(row.ip),
                Ok(ip) if ip == row.ip => Ok(ip),
                _ => Err(ResolveError::AmbiguousMac),
            };
        }
    }
    Ok(Some(Records { rows, addresses }))
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
struct Neighbor {
    ip: Ipv4Addr,
    name: String,
    mac: Option<Mac>,
    valid: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub name: String,
    pub ip: String,
    pub mac: Option<String>,
    pub gateway: bool,
}

impl Local {
    pub(crate) fn follow(&self, mac: &Mac) -> Result<Ipv4Addr, ResolveError> {
        let records = self.neighbors.as_ref().ok_or(ResolveError::Unavailable)?;
        records
            .addresses
            .get(mac)
            .copied()
            .unwrap_or(Err(ResolveError::MissingMac))
    }
}

impl Network {
    /// Editing a binding pins the connection and address configuration,
    /// not every other machine that happened to be in the neighbor cache.
    pub fn same_activation(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.uuid == other.uuid
            && self.name == other.name
            && self.medium == other.medium
            && self.bus == other.bus
            && self.owner == other.owner
            && self.active == other.active
            && self.path == other.path
            && self.binding == other.binding
            && match (&self.local, &other.local) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.interface == b.interface
                        && a.index == b.index
                        && a.addresses == b.addresses
                        && a.gateway == b.gateway
                }
                _ => false,
            }
    }

    /// Existing records only. The gateway can be offered as a fixed address
    /// even when the kernel has no corresponding MAC entry.
    pub fn candidates(&self) -> Vec<Candidate> {
        let Some(local) = &self.local else {
            return Vec::new();
        };
        let mut rows = BTreeMap::new();
        for row in local
            .neighbors
            .iter()
            .flat_map(|n| &n.rows)
            .filter(|r| r.valid)
        {
            rows.insert(
                row.ip,
                Candidate {
                    name: row.name.clone(),
                    ip: row.ip.to_string(),
                    mac: row
                        .mac
                        .as_ref()
                        .filter(|m| local.follow(m) == Ok(row.ip))
                        .map(|m| m.as_str().to_owned()),
                    gateway: Some(row.ip) == local.gateway,
                },
            );
        }
        if let Some(gateway) = local.gateway {
            rows.entry(gateway).or_insert_with(|| Candidate {
                name: String::new(),
                ip: gateway.to_string(),
                mac: None,
                gateway: true,
            });
        }
        let gateway = local.gateway.and_then(|ip| rows.remove(&ip));
        gateway.into_iter().chain(rows.into_values()).collect()
    }
}
