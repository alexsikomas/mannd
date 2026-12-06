use std::sync::{Arc, Mutex, PoisonError};

use tracing::info;
use zbus::{DBusError, OwnedObjectPath, interface};

use crate::store::Secret;

pub type AgentPassword = Arc<Mutex<Option<Secret>>>;

pub struct PasswordGuard {
    slot: AgentPassword,
}

impl PasswordGuard {
    pub fn set(slot: &AgentPassword, password: Option<&str>) -> Self {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = password.map(Secret::new);
        Self {
            slot: Arc::clone(slot),
        }
    }
}

impl Drop for PasswordGuard {
    fn drop(&mut self) {
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

pub struct IwdAgent {
    password: AgentPassword,
}

#[derive(Debug, DBusError)]
#[zbus(prefix = "net.connman.iwd.Agent.Error")]
enum IwdAgentError {
    Canceled,
}

impl IwdAgent {
    pub const fn new(password: AgentPassword) -> Self {
        Self { password }
    }
}

// [docs](https://kernel.googlesource.com/pub/scm/network/wireless/iwd/+/master/doc/agent-api.txt)
#[interface(name = "net.connman.iwd.Agent")]
#[allow(non_snake_case, clippy::unused_self, clippy::needless_pass_by_value)]
impl IwdAgent {
    fn release(&self) {
        info!("Release");
        *self.password.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn requestPassphrase(&self, network: OwnedObjectPath) -> Result<String, IwdAgentError> {
        let _ = network;
        info!("Passphrase has been requested");
        self.password
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|secret| secret.expose().to_string())
            .ok_or(IwdAgentError::Canceled)
    }

    // EAP is not supported yet, so the requests below are turned down.

    fn requestPrivateKeyPassphrase(
        &self,
        network: OwnedObjectPath,
    ) -> Result<String, IwdAgentError> {
        let _ = network;
        info!("Private Key Passphrase");
        Err(IwdAgentError::Canceled)
    }

    fn requestUserNameAndPassword(
        &self,
        network: OwnedObjectPath,
    ) -> Result<(String, String), IwdAgentError> {
        let _ = network;
        info!("Username and Password");
        Err(IwdAgentError::Canceled)
    }

    fn requestUserPassword(&self, network: OwnedObjectPath) -> Result<String, IwdAgentError> {
        let _ = network;
        info!("User Password");
        Err(IwdAgentError::Canceled)
    }

    fn cancel(&self) {
        info!("Cancel");
    }
}
