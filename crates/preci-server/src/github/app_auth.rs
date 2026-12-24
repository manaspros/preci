//! Who we are to GitHub: the App's credentials, its JWT, and installation tokens.
//!
//! <https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app>

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, bail};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::json;

use super::api::{Auth, Http, seconds, text, whole};
use super::{GithubError, Result};
use crate::settings;
use crate::store::Store;

const APP_ID: &str = "github_app_id";
const CLIENT_ID: &str = "github_client_id";
const SLUG: &str = "github_app_slug";
const PRIVATE_KEY: &str = "github_private_key";
const WEBHOOK_SECRET: &str = "github_webhook_secret";

/// Tokens last an hour. One this close to its end is replaced.
const RENEW_BEFORE: i64 = 300;

/// What GitHub hands out when the App is registered. Kept in the `settings` table.
#[derive(Clone)]
pub struct Credentials {
    pub app_id: u64,
    pub client_id: String,
    pub slug: String,
    /// PEM.
    pub private_key: String,
    pub webhook_secret: String,
}

impl Credentials {
    pub fn save(&self, store: &dyn Store) -> anyhow::Result<()> {
        if self.webhook_secret.is_empty() {
            bail!("GitHub gave the App no webhook secret, so its webhooks couldn't be checked");
        }
        self.signing_key()?;
        settings::set(store, APP_ID, &self.app_id.to_string())?;
        settings::set(store, CLIENT_ID, &self.client_id)?;
        settings::set(store, SLUG, &self.slug)?;
        settings::set(store, PRIVATE_KEY, &self.private_key)?;
        settings::set(store, WEBHOOK_SECRET, &self.webhook_secret)
    }

    /// `None` until the App is registered.
    pub fn load(store: &dyn Store) -> anyhow::Result<Option<Self>> {
        let Some(app_id) = app_id(store)? else {
            return Ok(None);
        };
        let get = |key: &str| {
            settings::get(store, key)?.with_context(|| format!("the setting `{key}` is missing"))
        };
        Ok(Some(Self {
            app_id,
            client_id: get(CLIENT_ID)?,
            slug: get(SLUG)?,
            private_key: get(PRIVATE_KEY)?,
            webhook_secret: get(WEBHOOK_SECRET)?,
        }))
    }

    fn signing_key(&self) -> anyhow::Result<EncodingKey> {
        EncodingKey::from_rsa_pem(self.private_key.as_bytes())
            .context("the GitHub App's private key can't be read")
    }

    /// Proves we are the App. Good only for asking for an installation token.
    fn jwt(&self, now: i64) -> Result<String> {
        // `iat` allows for a fast clock here; `exp` stays under GitHub's 10 minutes for a slow one.
        let claims = json!({"iat": now - 60, "exp": now + 540, "iss": self.client_id});
        let key = self.signing_key().map_err(GithubError::other)?;
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
            .map_err(GithubError::other)
    }
}

/// The App's id, which a ruleset names to pin `preci/verified` to this App.
pub fn app_id(store: &dyn Store) -> anyhow::Result<Option<u64>> {
    settings::get(store, APP_ID)?
        .map(|id| id.parse().context("the GitHub App's id isn't a number"))
        .transpose()
}

pub(super) fn webhook_secret(store: &dyn Store) -> anyhow::Result<Option<String>> {
    settings::get(store, WEBHOOK_SECRET)
}

struct Token {
    value: String,
    expires_at: i64,
}

/// (API address, client id, repo). Tokens stay in memory only.
type Key = (String, String, String);

/// The tokens one server asked for. Never shared by the process: another server may talk to another
/// GitHub at the same address.
#[derive(Default)]
pub(super) struct Tokens(Mutex<HashMap<Key, Token>>);

/// Gets tokens for one repo.
pub(super) struct Installation {
    pub credentials: Credentials,
    pub owner: String,
    pub name: String,
}

impl Installation {
    fn key(&self, http: &Http) -> Key {
        let repo = format!("{}/{}", self.owner, self.name);
        (http.base().into(), self.credentials.client_id.clone(), repo)
    }

    /// A token that can touch only this repo.
    pub fn token(&self, http: &Http, tokens: &Tokens) -> Result<String> {
        let now = http.now();
        let key = self.key(http);
        {
            let mut tokens = tokens.0.lock().unwrap_or_else(PoisonError::into_inner);
            tokens.retain(|_, token| token.expires_at - RENEW_BEFORE > now);
            if let Some(token) = tokens.get(&key) {
                return Ok(token.value.clone());
            }
        }
        let jwt = self.credentials.jwt(now)?;
        let auth = Auth::Bearer(&jwt);
        let url = http.url(&["repos", &self.owner, &self.name, "installation"])?;
        let found = match http.get(auth, url) {
            Err(GithubError::NotFound) => return Err(GithubError::NotInstalled),
            found => found?.json()?,
        };
        let id = whole(&found, "/id")?.to_string();
        let url = http.url(&["app", "installations", &id, "access_tokens"])?;
        let made = http
            .write(auth, "POST", url, &json!({"repositories": [self.name]}))?
            .json()?;
        let token = Token {
            value: text(&made, "/token")?,
            expires_at: seconds(&made, "/expires_at")?
                .ok_or_else(|| GithubError::other("GitHub sent a token without an end"))?,
        };
        let value = token.value.clone();
        tokens
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, token);
        Ok(value)
    }

    /// Forgets a token that GitHub no longer accepts, unless it was replaced meanwhile.
    pub fn forget(&self, http: &Http, tokens: &Tokens, value: &str) {
        let key = self.key(http);
        let mut tokens = tokens.0.lock().unwrap_or_else(PoisonError::into_inner);
        if tokens.get(&key).is_some_and(|token| token.value == value) {
            tokens.remove(&key);
        }
    }
}
