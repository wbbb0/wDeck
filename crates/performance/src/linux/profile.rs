use crate::Profile;
use async_io::Timer;
use futures_lite::future::{block_on, race};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    future::Future,
    time::{Duration, Instant},
};
use zbus::{
    zvariant::{OwnedValue, Value},
    Connection, Error, Message,
};

const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const INTERFACE: &str = "com.steampowered.SteamOSManager1.PerformanceProfile1";
const DEADLINE: Duration = Duration::from_millis(700);
const TIMED_OUT: &str = "performance profile service exceeded its operation deadline";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Endpoint {
    #[default]
    SteamOs,
    Armada,
}

impl Endpoint {
    pub(crate) fn selected() -> Self {
        if std::env::var_os("WDECK_PLATFORM").is_some_and(|platform| platform == "armada-aarch64") {
            Self::Armada
        } else {
            Self::SteamOs
        }
    }

    fn service(self) -> &'static str {
        match self {
            Self::SteamOs => "com.steampowered.SteamOSManager1",
            Self::Armada => "org.armada.Power",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::SteamOs => "/com/steampowered/SteamOSManager1",
            Self::Armada => "/org/armada/Power",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct PowerAuthority {
    #[serde(default)]
    pub endpoint: Endpoint,
    pub bus: String,
    pub owner: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    pub authority: PowerAuthority,
    pub profiles: Vec<Profile>,
    pub current: Profile,
}

#[derive(Debug)]
pub(crate) enum ReadError {
    Unsupported,
    Unavailable(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => format.write_str("performance profile API is unsupported"),
            Self::Unavailable(message) => format.write_str(message),
        }
    }
}

#[derive(Debug)]
pub(crate) struct WriteError {
    pub message: String,
    /// A request may have reached the service without a conclusive reply.
    pub pending: bool,
    pub sent: bool,
    pub external: bool,
}

#[derive(Default)]
pub(crate) struct Client {
    bus: Option<Bus>,
}

struct Bus {
    endpoint: Endpoint,
    connection: Connection,
    id: String,
}

pub(crate) fn deadline() -> Instant {
    Instant::now() + DEADLINE
}

fn timed_out() -> ReadError {
    ReadError::Unavailable(TIMED_OUT.into())
}

fn bounded<T>(
    deadline: Instant,
    operation: impl Future<Output = Result<T, ReadError>>,
) -> Result<T, ReadError> {
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    block_on(race(
        async {
            Timer::at(deadline).await;
            Err(timed_out())
        },
        operation,
    ))
}

impl Client {
    pub(crate) fn snapshot(
        &mut self,
        endpoint: Endpoint,
        deadline: Instant,
    ) -> Result<Snapshot, ReadError> {
        let result = bounded(deadline, async {
            if self.bus.as_ref().is_none_or(|bus| bus.endpoint != endpoint) {
                self.bus = Some(Bus::connect(endpoint).await?);
            }
            self.bus.as_ref().expect("connected bus").snapshot().await
        });
        if matches!(result, Err(ReadError::Unavailable(_))) {
            self.bus = None;
        }
        result
    }

    pub(crate) fn set(
        &mut self,
        authority: &PowerAuthority,
        expected: Profile,
        value: Profile,
        deadline: Instant,
    ) -> Result<(), WriteError> {
        let pending = Cell::new(false);
        let sent = Cell::new(false);
        let external = Cell::new(false);
        let result = bounded(deadline, async {
            // A write always uses the exact channel that produced the snapshot. In
            // particular, a restarted bus can reuse the same unique service name.
            let bus = self
                .bus
                .as_ref()
                .filter(|bus| bus.endpoint == authority.endpoint && bus.id == authority.bus)
                .ok_or_else(changed)?;
            let owner = &authority.owner;
            if bus.owner().await? != *owner {
                return Err(changed());
            }
            if bus.current(owner).await? != expected {
                external.set(true);
                return Err(changed());
            }
            if bus.owner().await? != *owner {
                return Err(changed());
            }
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            sent.set(true);
            pending.set(true);
            let result = bus
                .property_call(
                    owner,
                    "Set",
                    &(
                        INTERFACE,
                        "PerformanceProfile",
                        Value::from(value.service_name()),
                    ),
                )
                .await;
            // A definitive rejection or an actual readback resolves the write.
            // A missing reply or confirmation leaves the recorded request pending.
            if result.as_ref().is_err_and(completed_error) {
                pending.set(false);
            }
            result.map_err(unavailable)?;
            let actual = bus.current(owner).await?;
            if bus.owner().await? != *owner {
                return Err(changed());
            }
            pending.set(false);
            if actual != value {
                return Err(ReadError::Unavailable(
                    "system performance profile readback differs".into(),
                ));
            }
            Ok(())
        });
        if matches!(result, Err(ReadError::Unavailable(_))) {
            self.bus = None;
        }
        result.map_err(|error| WriteError {
            message: error.to_string(),
            pending: pending.get(),
            sent: sent.get(),
            external: external.get(),
        })
    }
}

impl Bus {
    async fn connect(endpoint: Endpoint) -> Result<Self, ReadError> {
        let connection = match endpoint {
            Endpoint::SteamOs => Connection::session().await,
            Endpoint::Armada => Connection::system().await,
        }
        .map_err(unavailable)?;
        let id: String = connection
            .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "GetId", &())
            .await
            .map_err(unavailable)?
            .body()
            .deserialize()
            .map_err(unavailable)?;
        Ok(Self {
            endpoint,
            connection,
            id,
        })
    }

    async fn owner(&self) -> Result<String, ReadError> {
        let name: String = self
            .connection
            .call_method(
                Some(DBUS),
                DBUS_PATH,
                Some(DBUS),
                "GetNameOwner",
                &(self.endpoint.service(),),
            )
            .await
            .map_err(unavailable)?
            .body()
            .deserialize()
            .map_err(unavailable)?;
        if !name.starts_with(':') {
            return Err(changed());
        }
        Ok(name)
    }

    async fn snapshot(&self) -> Result<Snapshot, ReadError> {
        let owner = self.owner().await?;
        let current = self.current(&owner).await?;
        let values = self
            .property(&owner, "AvailablePerformanceProfiles")
            .await?;
        let names = Vec::<String>::try_from(values).map_err(unavailable)?;
        let profiles: Vec<_> = Profile::ALL
            .iter()
            .copied()
            .filter(|profile| names.iter().any(|name| name == profile.service_name()))
            .collect();
        if self.owner().await? != owner {
            return Err(changed());
        }
        if profiles.is_empty() {
            return Err(ReadError::Unsupported);
        }
        if !profiles.contains(&current) {
            return Err(ReadError::Unavailable(
                "current profile is outside the advertised profiles".into(),
            ));
        }
        Ok(Snapshot {
            authority: PowerAuthority {
                endpoint: self.endpoint,
                bus: self.id.clone(),
                owner,
            },
            profiles,
            current,
        })
    }

    async fn current(&self, owner: &str) -> Result<Profile, ReadError> {
        let value = self.property(owner, "PerformanceProfile").await?;
        let name = String::try_from(value).map_err(unavailable)?;
        Profile::from_service(&name)
            .ok_or_else(|| ReadError::Unavailable("system performance profile is unknown".into()))
    }

    async fn property(&self, owner: &str, property: &str) -> Result<OwnedValue, ReadError> {
        let result = self
            .property_call(owner, "Get", &(INTERFACE, property))
            .await;
        result
            .map_err(|error| match error_name(&error) {
                Some(
                    "UnknownMethod" | "UnknownInterface" | "UnknownObject" | "UnknownProperty",
                ) => ReadError::Unsupported,
                _ => unavailable(error),
            })?
            .body()
            .deserialize()
            .map_err(unavailable)
    }

    async fn property_call<B>(&self, owner: &str, method: &str, body: &B) -> Result<Message, Error>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        // Only the bus daemon is addressed by a well-known name. Using the unique
        // owner for properties cannot start or redirect to an activatable service.
        self.connection
            .call_method(
                Some(owner),
                self.endpoint.path(),
                Some(PROPERTIES),
                method,
                body,
            )
            .await
    }
}

fn error_name(error: &Error) -> Option<&str> {
    if let Error::MethodError(name, _, _) = error {
        name.as_str().strip_prefix("org.freedesktop.DBus.Error.")
    } else {
        None
    }
}

fn completed_error(error: &Error) -> bool {
    matches!(
        error_name(error),
        Some(
            "AccessDenied"
                | "AuthFailed"
                | "InvalidArgs"
                | "PropertyReadOnly"
                | "UnknownMethod"
                | "UnknownInterface"
                | "UnknownObject"
                | "UnknownProperty"
        )
    )
}

fn unavailable(error: impl std::fmt::Display) -> ReadError {
    ReadError::Unavailable(format!("performance profile service: {error}"))
}

fn changed() -> ReadError {
    ReadError::Unavailable("performance profile service authority or current value changed".into())
}
