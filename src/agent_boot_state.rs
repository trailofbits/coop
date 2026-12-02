//! Durable record of whether the current VM boot completed agent bootstrap.
//!
//! A missing record on an older running instance means unknown, not enabled:
//! automatic maintenance restarts must not start agent bootstrap by guessing.

use std::ffi::OsStr;

use anyhow::{Result, bail};

use crate::config::Instance;

const NAME: &str = "agent-boot-state";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentBootState {
    Disabled,
    Enabled,
}

impl AgentBootState {
    pub(crate) fn load(inst: &Instance) -> Result<Option<Self>> {
        let Some(value) = crate::fs_util::read_optional_private(&inst.dir.join(NAME))? else {
            return Ok(None);
        };
        Self::parse(&value).map(Some)
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "disabled\n" => Ok(Self::Disabled),
            "enabled\n" => Ok(Self::Enabled),
            _ => bail!("Invalid agent boot state"),
        }
    }

    pub(crate) fn save(self, inst: &Instance) -> Result<()> {
        let content = match self {
            Self::Disabled => b"disabled\n".as_slice(),
            Self::Enabled => b"enabled\n".as_slice(),
        };
        crate::fs_util::PrivateDir::open_existing(&inst.dir)?
            .write_atomic_durable(OsStr::new(NAME), content)
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "test fixture and assertions")]
mod tests {
    use super::AgentBootState;
    use crate::config::{FirecrackerControlMode, ImageName, Instance, InstanceIndex, InstanceName};

    #[test]
    fn missing_boot_state_defaults_to_unknown_and_replacements_are_durable() {
        let root = crate::test_support::private_tempdir().unwrap();
        let inst = Instance {
            name: InstanceName::new("boot-state").unwrap(),
            index: InstanceIndex::new(0).unwrap(),
            dir: root.path().to_path_buf(),
            image: ImageName::new("base").unwrap(),
            firecracker_control: FirecrackerControlMode::LegacyTcp,
        };
        assert_eq!(AgentBootState::load(&inst).unwrap(), None);
        AgentBootState::Enabled.save(&inst).unwrap();
        assert_eq!(
            AgentBootState::load(&inst).unwrap(),
            Some(AgentBootState::Enabled)
        );
        AgentBootState::Disabled.save(&inst).unwrap();
        assert_eq!(
            AgentBootState::load(&inst).unwrap(),
            Some(AgentBootState::Disabled)
        );
        std::fs::write(inst.dir.join("agent-boot-state"), "unknown\n").unwrap();
        assert!(AgentBootState::load(&inst).is_err());
    }
}
