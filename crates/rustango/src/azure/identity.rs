//! Which Microsoft Entra ID identity signs in.

use std::path::PathBuf;

use super::AzureAuthError;

/// Which Entra ID identity signs in. Give it to
/// [`AzureCredential::new`](super::AzureCredential::new).
#[derive(Clone)]
#[non_exhaustive]
pub enum AzureIdentity {
    /// A managed identity: App Service (`IDENTITY_ENDPOINT`) or the VM
    /// metadata service. `client_id` picks a user-assigned identity.
    ManagedIdentity { client_id: Option<String> },
    /// Workload identity: a federated token file, as on AKS.
    WorkloadIdentity {
        tenant_id: String,
        client_id: String,
        token_file: PathBuf,
    },
    /// An app registration's client secret.
    ClientSecret {
        tenant_id: String,
        client_id: String,
        client_secret: String,
    },
}

impl AzureIdentity {
    /// The system-assigned managed identity.
    #[must_use]
    pub fn managed_identity() -> Self {
        Self::ManagedIdentity { client_id: None }
    }

    /// Workload identity when `AZURE_FEDERATED_TOKEN_FILE` is set, else
    /// the system-assigned managed identity.
    ///
    /// # Errors
    /// [`AzureAuthError::NotConfigured`] when the token file is set but
    /// `AZURE_TENANT_ID` or `AZURE_CLIENT_ID` is not.
    pub fn from_env() -> Result<Self, AzureAuthError> {
        if std::env::var_os("AZURE_FEDERATED_TOKEN_FILE").is_some() {
            Self::workload_identity_from_env()
        } else {
            Ok(Self::managed_identity())
        }
    }

    /// Workload identity from `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` and
    /// `AZURE_FEDERATED_TOKEN_FILE`, which AKS sets on the pod.
    ///
    /// # Errors
    /// [`AzureAuthError::NotConfigured`] when one of them is missing.
    pub fn workload_identity_from_env() -> Result<Self, AzureAuthError> {
        let var = |name: &str| {
            std::env::var(name)
                .map_err(|_| AzureAuthError::NotConfigured(format!("{name} is not set")))
        };
        Ok(Self::WorkloadIdentity {
            tenant_id: var("AZURE_TENANT_ID")?,
            client_id: var("AZURE_CLIENT_ID")?,
            token_file: var("AZURE_FEDERATED_TOKEN_FILE")?.into(),
        })
    }

    /// A tenant id goes into a URL path: refuse anything but a GUID or domain.
    pub(super) fn validate(&self) -> Result<(), AzureAuthError> {
        let tenant = match self {
            Self::ManagedIdentity { .. } => return Ok(()),
            Self::WorkloadIdentity { tenant_id, .. } | Self::ClientSecret { tenant_id, .. } => {
                tenant_id
            }
        };
        let ok = !tenant.is_empty()
            && tenant
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        if ok {
            Ok(())
        } else {
            Err(AzureAuthError::NotConfigured(
                "the Azure tenant id is not valid".into(),
            ))
        }
    }

    /// The token comes over plain HTTP from the local host.
    pub(super) fn is_managed(&self) -> bool {
        matches!(self, Self::ManagedIdentity { .. })
    }
}

impl std::fmt::Debug for AzureIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManagedIdentity { client_id } => f
                .debug_struct("ManagedIdentity")
                .field("client_id", client_id)
                .finish(),
            Self::WorkloadIdentity {
                tenant_id,
                client_id,
                token_file,
            } => f
                .debug_struct("WorkloadIdentity")
                .field("tenant_id", tenant_id)
                .field("client_id", client_id)
                .field("token_file", token_file)
                .finish(),
            Self::ClientSecret {
                tenant_id,
                client_id,
                ..
            } => f
                .debug_struct("ClientSecret")
                .field("tenant_id", tenant_id)
                .field("client_id", client_id)
                .field("client_secret", &"<redacted>")
                .finish(),
        }
    }
}
