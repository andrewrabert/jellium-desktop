use std::fmt;
use std::io::{self, ErrorKind};
use std::ops::Deref;
use std::path::Path;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
pub struct InstanceId(Uuid);

impl InstanceId {
    fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Deref for InstanceId {
    type Target = Uuid;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.simple())
    }
}

impl Serialize for InstanceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0.simple())
    }
}

impl<'de> Deserialize<'de> for InstanceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Uuid::try_parse(&raw).map(Self).map_err(de::Error::custom)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct Instance {
    id: InstanceId,
}

const FILE_NAME: &str = "instance.json";

impl Instance {
    /// # Errors
    /// Fails when the instance file cannot be read or is malformed, or a newly
    /// minted instance cannot be saved.
    pub fn for_config_dir(config_dir: &Path) -> io::Result<Self> {
        let path = config_dir.join(FILE_NAME);
        if let Some(instance) = Self::read(&path)? {
            return Ok(instance);
        }
        let instance = Self::mint();
        instance.save(&path)?;
        Ok(instance)
    }

    #[must_use]
    pub const fn id(&self) -> InstanceId {
        self.id
    }

    fn mint() -> Self {
        Self {
            id: InstanceId::new(),
        }
    }

    fn read(path: &Path) -> io::Result<Option<Self>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("read {}: {e}", path.display()),
                ));
            }
        };
        serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("parse {}: {e}", path.display()),
            )
        })
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        jfn_paths::write_atomic(path, &bytes)
            .map_err(|e| io::Error::new(e.kind(), format!("write {}: {e}", path.display())))
    }
}
