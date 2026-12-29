use std::sync::Arc;

use auth::models::MinecraftAccessToken;
use bridge::{account::Account, message::MessageToFrontend};
use indexmap::IndexMap;
use schema::{minecraft_profile::MinecraftProfileResponse, unique_bytes::UniqueBytes};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub struct MinecraftLoginInfo {
    pub uuid: Uuid,
    pub username: Arc<str>,
    pub access_token: Option<MinecraftAccessToken>,
    pub is_cubelauncher: bool,
    pub custom_skin: Option<UniqueBytes>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct BackendAccountInfo {
    pub accounts: IndexMap<Uuid, BackendAccount>,
    pub selected_account: Option<Uuid>,
}

impl BackendAccountInfo {
    pub fn create_update_message(&self) -> MessageToFrontend {
        let mut accounts = Vec::with_capacity(self.accounts.len());
        for uuid in self.accounts.keys().copied() {
            let Some(account) = self.accounts.get(&uuid) else {
                continue;
            };
            accounts.push(Account {
                uuid,
                username: account.username.clone(),
                offline: account.offline,
                is_cubelauncher: account.is_cubelauncher,
                head: account.head.clone(),
            });
        }
        MessageToFrontend::AccountsUpdated {
            accounts: accounts.into(),
            selected_account: self.selected_account,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackendAccount {
    pub username: Arc<str>,
    #[serde(default)]
    pub offline: bool,
    #[serde(default)]
    pub is_cubelauncher: bool,
    #[serde(default)]
    pub access_token: Option<Arc<str>>,
    #[serde(default)]
    pub client_token: Option<Arc<str>>,
    pub head: Option<UniqueBytes>,
    #[serde(default)]
    pub custom_skin: Option<UniqueBytes>,
    #[serde(default)]
    pub custom_skin_variant: Option<schema::minecraft_profile::SkinVariant>,
}

impl BackendAccount {
    pub fn new_from_profile(profile: &MinecraftProfileResponse) -> Self {
        Self {
            username: profile.name.clone(),
            offline: false,
            is_cubelauncher: false,
            access_token: None,
            client_token: None,
            head: None,
            custom_skin: None,
            custom_skin_variant: None,
        }
    }
}
