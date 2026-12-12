use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use blake2::{
    digest::{consts::U32, KeyInit, Mac},
    Blake2bMac,
};
use log::{debug, error, info};
use nostr::{Event, PublicKey, ToBech32};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock};

use crate::{
    api::{
        extractors::{AuthError, AuthedJson, NostrAuth},
        routes::ApiError,
    },
    domain::{
        self,
        users::{
            hash_auth_key, verify_auth_key, AuthKey, NewUsernameUser, PasswordError, PowProof,
        },
    },
    infra::lnurl::{LightningAddress, LnurlError, LnurlPay},
    startup::AppState,
    templates::{assets, format::short_npub},
};

/// Map a credential-hashing failure to a safe client error, logging the cause.
fn credential_error(e: PasswordError) -> domain::Error {
    error!("Credential processing failed: {}", e);
    domain::Error::BadRequest("Failed to process credentials".to_string())
}

fn credential_task_error(e: tokio::task::JoinError) -> ApiError {
    error!("Credential task failed: {}", e);
    ApiError::Status(StatusCode::INTERNAL_SERVER_ERROR)
}

// Bound both active Argon2 work and admission. The permit lives in the blocking
// closure, so cancelling its HTTP request cannot admit replacement work early.
static CREDENTIAL_WORK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const MAX_RESET_CHALLENGES: usize = 4096;
const RESET_CHALLENGE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Reject overload before creating or queueing an expensive blocking task.
async fn hash_auth_key_blocking(key: AuthKey) -> Result<String, ApiError> {
    let permit = CREDENTIAL_WORK
        .try_acquire()
        .map_err(|_| ApiError::Status(StatusCode::TOO_MANY_REQUESTS))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hash_auth_key(&key)
    })
    .await
    .map_err(credential_task_error)?
    .map_err(|e| ApiError::from(credential_error(e)))
}

async fn verify_auth_key_blocking(
    key: AuthKey,
    stored_hash: Option<String>,
) -> Result<bool, ApiError> {
    let permit = CREDENTIAL_WORK
        .try_acquire()
        .map_err(|_| ApiError::Status(StatusCode::TOO_MANY_REQUESTS))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        verify_auth_key(&key, stored_hash.as_deref())
    })
    .await
    .map_err(credential_task_error)?
    .map_err(|e| ApiError::from(credential_error(e)))
}

fn unix_now() -> u64 {
    u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap_or_default()
}

/// A proof-of-work challenge for creating an account (see `domain::users::SignupPow`), or 204
/// when sign-ups need none. Signing in never needs one.
pub async fn signup_pow_challenge(
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    let pow = &state.signup_pow;
    if !pow.enabled() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let difficulty = pow.required_bits(&state.users_info).await?;
    Ok(Json(pow.issue(difficulty, unix_now())).into_response())
}

/// Spend the proof of work an account creation carries, when sign-ups need one. Checked before
/// the Lightning Address, so the server makes no outbound request for an unpaid sign-up.
async fn spend_signup_pow(state: &AppState, proof: &PowProof) -> Result<(), ApiError> {
    let pow = &state.signup_pow;
    if !pow.enabled() {
        return Ok(());
    }
    let required = pow.required_bits(&state.users_info).await?;
    pow.verify(proof, required, unix_now())
        .map_err(|rejection| {
            info!("Sign-up proof of work refused: {}", rejection.label());
            ApiError::from(rejection)
        })
}

/// What logging in returns: the account, and how the header shows the player.
#[derive(Serialize)]
pub struct LoginResponse {
    #[serde(flatten)]
    pub user: domain::users::User,
    pub account: Option<AccountBadge>,
}

/// The logged-in player as the header shows them: the name other players see and their avatar.
#[derive(Debug, Serialize)]
pub struct AccountBadge {
    pub name: String,
    pub avatar: Option<AvatarImages>,
    /// Set for password accounts so recovery prompts can link directly to "Show my recovery key".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// True when the account has at least one passkey registered.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub has_passkey: bool,
    /// True when a passkey account has not yet confirmed saving its recovery key before entering.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub requires_recovery_key_save: bool,
}

#[derive(Debug, Serialize)]
pub struct AvatarImages {
    pub animated: &'static str,
    /// The first frame, for players who ask for reduced motion.
    pub still: &'static str,
}

/// The name is the leaderboard name, else the username, else the short npub. `None` when the
/// account can't be read, which never fails the request it rides on: the header just stays
/// without it.
async fn account_badge(state: &AppState, npub: &str) -> Option<AccountBadge> {
    let (name_and_avatar, user, has_passkey, requires_save) = tokio::join!(
        state.users_info.name_and_avatar_by_pubkey(npub),
        state.users_info.login(npub.to_string()),
        state.users_info.has_passkey(npub),
        state.users_info.requires_recovery_key_save(npub),
    );
    let (name, avatar) = match name_and_avatar {
        Ok(found) => found,
        Err(error) => {
            error!("the header's name and avatar for {npub} were not read: {error}");
            return None;
        }
    };
    let username = user.ok().and_then(|u| u.username);
    Some(AccountBadge {
        name: name.unwrap_or_else(|| short_npub(npub)),
        avatar: avatar_images(avatar.as_deref()),
        username,
        has_passkey: has_passkey.unwrap_or(false),
        requires_recovery_key_save: requires_save.unwrap_or(false),
    })
}

/// The images for the avatar an account stores as `id`. `None` for none, and for an id no
/// longer among `assets::AVATARS`.
fn avatar_images(id: Option<&str>) -> Option<AvatarImages> {
    id.and_then(assets::avatar).map(|avatar| AvatarImages {
        animated: avatar.animated.url,
        still: avatar.still.url,
    })
}

pub async fn login(
    NostrAuth { pubkey, .. }: NostrAuth,
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, ApiError> {
    let pubkey = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    debug!("login with pubkey: {}", pubkey);

    match state.users_info.login(pubkey.clone()).await {
        Ok(user) => Ok((
            StatusCode::CREATED,
            Json(LoginResponse {
                user,
                account: account_badge(&state, &pubkey).await,
            }),
        )),
        Err(domain::Error::NotFound(e)) => {
            // A key with no account yet: the client offers registration.
            info!("Login for an unknown account: {}", e);
            Err(ApiError::from(AuthError::InvalidLogin))
        }
        Err(e) => {
            error!("Failed to login: {}", e);
            Err(ApiError::from(e))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterPayload {
    pub encrypted_bitcoin_private_key: String,
    pub network: String,
    /// LUD-16 address winnings are paid to.
    pub lightning_address: String,
    /// The name this account's own Nostr profile carries, read by the page from
    /// `ui_settings.profile_relays` (`shared/nostr_profile.js`). A Nostr-extension
    /// account has no username to be known by, so this is the name it arrives
    /// with. Best effort: a name this site cannot accept, or one another account
    /// already holds, is dropped and never fails the sign-up.
    #[serde(default)]
    pub display_name: Option<String>,
}

/// What a Nostr-extension sign-up sends: the account, its proof of work and the avatar picked,
/// if any.
#[derive(Deserialize)]
pub struct RegisterRequest {
    #[serde(flatten)]
    pub account: RegisterPayload,
    #[serde(flatten)]
    pub pow: PowProof,
    #[serde(default)]
    pub avatar: Option<String>,
}

/// How long saving a Lightning Address waits for its provider, resolving it and making an
/// invoice together, so signing up stays quick.
const ADDRESS_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Parse a Lightning Address and check it can be paid before it is stored, so a typo, a dead
/// provider or an address on another network fails at signup instead of at payout time.
async fn checked_lightning_address(
    state: &AppState,
    raw: &str,
) -> Result<LightningAddress, ApiError> {
    check_lightning_address(state.lnurl.as_ref(), &state.network, raw)
        .await
        .map_err(|message| ApiError::from(domain::Error::BadRequest(message)))
}

/// Resolve `raw` and ask its provider for an invoice of the smallest amount it takes, which must
/// decode, match that amount and be for `network`, the network payouts are made on (the check
/// payouts make; see `PayRequest::verify_invoice`). The invoice is never paid. Every failure is
/// one sentence for the player.
pub(crate) async fn check_lightning_address(
    lnurl: &dyn LnurlPay,
    network: &str,
    raw: &str,
) -> Result<LightningAddress, String> {
    let address = LightningAddress::parse(raw).map_err(|e| e.to_string())?;
    let domain = address.domain();
    let checked = tokio::time::timeout(ADDRESS_CHECK_TIMEOUT, async {
        let request = lnurl
            .resolve(&address)
            .await
            .map_err(|error| unresolved(&address, error))?;
        lnurl
            .request_invoice(&request, request.min_sendable_msat())
            .await
            .map_err(|error| no_invoice(&address, network, error))
    })
    .await;
    match checked {
        Ok(Ok(_invoice)) => Ok(address),
        Ok(Err(message)) => Err(message),
        Err(_) => Err(format!(
            "{domain} took too long to answer for {address} — check the address, or try again shortly."
        )),
    }
}

/// Why `address` did not resolve to an LNURL-pay endpoint.
fn unresolved(address: &LightningAddress, error: LnurlError) -> String {
    let domain = address.domain();
    match error {
        LnurlError::Status(404) => format!("{domain} has no Lightning Address {address}"),
        LnurlError::NotPublic(_)
        | LnurlError::Request(_)
        | LnurlError::Timeout
        | LnurlError::Status(_) => format!(
            "Could not reach {domain} to check {address} — check the address, or try again shortly."
        ),
        LnurlError::Provider(reason) => {
            format!("{domain} says {address} cannot receive payments: {reason}")
        }
        error => format!("{address} is not a Lightning Address this site can pay: {error}."),
    }
}

/// Why `address`'s provider gave no invoice payouts on `network` could pay.
fn no_invoice(address: &LightningAddress, network: &str, error: LnurlError) -> String {
    let domain = address.domain();
    match error {
        LnurlError::InvoiceMismatch("wrong network") => {
            let network = match network {
                "bitcoin" => "Bitcoin mainnet",
                other => other,
            };
            format!(
                "{address} receives on a different Bitcoin network. This site pays out on {network}: use a Lightning Address for {network}."
            )
        }
        LnurlError::NotPublic(_)
        | LnurlError::Request(_)
        | LnurlError::Timeout
        | LnurlError::Status(_) => format!(
            "{domain} did not return an invoice for {address} — try again shortly, or use another address."
        ),
        LnurlError::Provider(reason) => {
            format!("{domain} would not make an invoice for {address}: {reason}")
        }
        error => format!("{domain} did not return a usable invoice for {address}: {error}."),
    }
}

pub async fn register(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body:
            RegisterRequest {
                account: body,
                pow,
                avatar,
            },
    }: AuthedJson<RegisterRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let pubkey = pubkey.to_bech32().unwrap_or_else(|never| match never {});

    debug!("registering user: {}", pubkey);
    let avatar = checked_avatar(avatar.as_deref())?;
    spend_signup_pow(&state, &pow).await?;
    let address = checked_lightning_address(&state, &body.lightning_address).await?;
    // The profile name the page read, when this site can accept its shape. An
    // unusable one is dropped here rather than refused, so a sign-up never fails
    // over a name the player did not type.
    let profile_name = body
        .display_name
        .as_deref()
        .and_then(|name| checked_display_name(name).ok())
        .flatten();
    let body = RegisterPayload {
        lightning_address: address.to_string(),
        display_name: None,
        ..body
    };
    match state.users_info.register(pubkey.clone(), body).await {
        Ok(user_info) => {
            // After the account exists, so a name another player already holds
            // leaves a working account rather than failing the sign-up.
            if let Some(name) = profile_name {
                if let Err(error) = state.users_info.set_display_name(&pubkey, Some(name)).await {
                    debug!("the profile name of {pubkey} was not taken up: {error}");
                }
            }
            save_signup_avatar(&state, &pubkey, avatar).await;
            Ok((StatusCode::CREATED, Json(user_info)))
        }
        Err(e) => {
            error!("failed to register: {}", e);
            Err(ApiError::from(e))
        }
    }
}

// No `Debug`/`Clone`: the payloads carry login credentials.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsernameRegisterPayload {
    pub username: String,
    pub auth_key: AuthKey,
    pub encrypted_nsec: String,
    pub encrypted_bitcoin_private_key: String,
    pub network: String,
    pub lightning_address: String,
    /// The sign-up's proof of work; see [`PowProof`].
    #[serde(default)]
    pub pow_challenge: Option<String>,
    #[serde(default)]
    pub pow_nonce: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsernameRegisterResponse {
    pub nostr_pubkey: String,
    pub username: String,
    pub lightning_address: String,
}

fn validate_username(username: &str) -> Result<(), String> {
    if username.len() < 3 {
        return Err("Username must be at least 3 characters".to_string());
    }
    if username.len() > 32 {
        return Err("Username must be at most 32 characters".to_string());
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(
            "Username can only contain letters, numbers, underscores, and hyphens".to_string(),
        );
    }
    if !username
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
    {
        return Err("Username must start with a letter".to_string());
    }
    Ok(())
}

/// Signed with the account's Nostr key, so a username can only ever be bound
/// to a pubkey whose owner asked for it.
pub async fn register_username(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        mut body,
    }: AuthedJson<UsernameRegisterPayload>,
) -> Result<impl IntoResponse, ApiError> {
    let nostr_pubkey = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    debug!("registering user with username: {}", body.username);

    if let Err(e) = validate_username(&body.username) {
        return Err(ApiError::from(domain::Error::BadRequest(e)));
    }
    let avatar = checked_avatar(body.avatar.as_deref())?;
    let pow = PowProof {
        pow_challenge: body.pow_challenge.take(),
        pow_nonce: body.pow_nonce.take(),
    };
    spend_signup_pow(&state, &pow).await?;
    let lightning_address = checked_lightning_address(&state, &body.lightning_address)
        .await?
        .to_string();

    match state
        .users_info
        .get_pubkey_by_username(&body.username)
        .await
    {
        // A retry by the same account is idempotent.
        Ok(owner) if owner == nostr_pubkey => {
            return Ok((
                StatusCode::CREATED,
                Json(UsernameRegisterResponse {
                    nostr_pubkey,
                    username: body.username,
                    lightning_address,
                }),
            ));
        }
        Ok(_) => {
            return Err(ApiError::from(domain::Error::BadRequest(
                "Username is already taken".to_string(),
            )));
        }
        Err(domain::Error::NotFound(_)) => {}
        Err(e) => return Err(ApiError::from(e)),
    }

    // A username is the name players see when an account sets no leaderboard name, so it may
    // not be one another account already shows as. Without this, a sign-up could take a
    // player's leaderboard name as its username and appear as them.
    if state
        .users_info
        .display_name_held(&body.username, &nostr_pubkey)
        .await?
    {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Username is already taken".to_string(),
        )));
    }

    let password_hash = hash_auth_key_blocking(body.auth_key).await?;

    let user = match state
        .users_info
        .register_username_user(NewUsernameUser {
            nostr_pubkey,
            username: body.username.clone(),
            password_hash,
            encrypted_nsec: body.encrypted_nsec,
            encrypted_bitcoin_private_key: body.encrypted_bitcoin_private_key,
            network: body.network,
            lightning_address,
        })
        .await
    {
        Ok(user) => user,
        Err(e) => {
            error!("failed to register username user {}: {}", body.username, e);
            return Err(ApiError::from(e));
        }
    };
    save_signup_avatar(&state, &user.nostr_pubkey, avatar).await;

    Ok((
        StatusCode::CREATED,
        Json(UsernameRegisterResponse {
            nostr_pubkey: user.nostr_pubkey,
            username: user.username.unwrap_or_default(),
            lightning_address: user.lightning_address.unwrap_or_default(),
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsernameLoginPayload {
    pub username: String,
    pub auth_key: AuthKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsernameLoginResponse {
    pub encrypted_nsec: String,
    pub encrypted_bitcoin_private_key: String,
    pub network: String,
    pub nostr_pubkey: String,
    pub lightning_address: Option<String>,
}

pub async fn login_username(
    State(state): State<Arc<AppState>>,
    Json(body): Json<UsernameLoginPayload>,
) -> Result<impl IntoResponse, ApiError> {
    debug!("username login attempt for: {}", body.username);

    let user_result = state.users_info.get_user_by_username(&body.username).await;

    let user = match user_result {
        Ok(user) => Some(user),
        Err(domain::Error::NotFound(_)) => None,
        Err(e) => {
            error!("Failed to get user by username: {}", e);
            return Err(ApiError::from(e));
        }
    };

    // Unknown users are checked against a dummy hash so timing does not
    // reveal whether the username exists.
    let stored_hash = user.as_ref().and_then(|u| u.password_hash.clone());
    let valid = verify_auth_key_blocking(body.auth_key, stored_hash).await?;

    let user = match user {
        Some(u) if valid => u,
        _ => return Err(ApiError::from(AuthError::InvalidLogin)),
    };

    let encrypted_nsec = user.encrypted_nsec.ok_or_else(|| {
        error!("User {} has no encrypted nsec", body.username);
        AuthError::InvalidLogin
    })?;

    Ok((
        StatusCode::OK,
        Json(UsernameLoginResponse {
            encrypted_nsec,
            encrypted_bitcoin_private_key: user.encrypted_bitcoin_private_key,
            network: user.network,
            nostr_pubkey: user.nostr_pubkey,
            lightning_address: user.lightning_address,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightningAddressPayload {
    pub lightning_address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LightningAddressResponse {
    pub lightning_address: String,
}

/// Change where winnings are paid. Signed with the account's Nostr key.
pub async fn set_lightning_address(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<LightningAddressPayload>,
) -> Result<impl IntoResponse, ApiError> {
    let nostr_pubkey = match pubkey.to_bech32() {
        Ok(encoded) => encoded,
        Err(never) => match never {},
    };
    // Verify the signing key belongs to a registered account before making any outbound
    // LNURL-pay resolution/invoice HTTP requests.
    state.users_info.login(nostr_pubkey.clone()).await?;
    let address = checked_lightning_address(&state, &body.lightning_address).await?;
    state
        .users_info
        .update_lightning_address(&nostr_pubkey, address.to_string())
        .await?;
    Ok((
        StatusCode::OK,
        Json(LightningAddressResponse {
            lightning_address: address.to_string(),
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayNamePayload {
    /// Blank or missing clears it.
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DisplayNameResponse {
    pub display_name: Option<String>,
    pub account: Option<AccountBadge>,
}

/// A leaderboard name, its spaces tidied: 3 to 24 ASCII letters, digits, spaces, `_`, `-` or
/// `.`, starting with a letter or digit. It can't look like the npub other players show as.
/// Blank means none, and the player is then known by their username.
///
/// A name equal to the account's own username is allowed: the username is this site's public
/// handle (see [`lookup_player_names`]), so there is nothing to keep private by refusing it.
/// Another account's name is still refused, by `UserInfo::set_display_name`.
fn checked_display_name(name: &str) -> Result<Option<String>, String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Ok(None);
    }
    if !(3..=24).contains(&name.len()) {
        return Err("A leaderboard name is 3 to 24 characters".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.'))
    {
        return Err("Use letters, numbers, spaces, _, - or .".to_string());
    }
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err("Start with a letter or a number".to_string());
    }
    if name.to_ascii_lowercase().starts_with("npub") {
        return Err("A leaderboard name can't start with npub".to_string());
    }
    Ok(Some(name))
}

/// Most pubkeys one name lookup resolves. The watch party asks only for the
/// authors of the messages on screen.
const MAX_NAME_LOOKUPS: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NameLookupPayload {
    /// x-only public keys, 64 lowercase hex digits each, as signed events carry them.
    pub pubkeys: Vec<String>,
}

#[derive(Serialize)]
pub struct NameLookupResponse {
    /// Each pubkey that has a name, keyed by the hex the request used. A pubkey
    /// with no name is left out, and the page shows its npub instead.
    pub names: HashMap<String, String>,
    /// Each pubkey that picked an avatar, keyed the same way. The page shows it after the name.
    pub avatars: HashMap<String, AvatarImages>,
}

/// Names and avatars for the authors of the watch party's chat messages, so a reader
/// recognizes who they are playing against.
///
/// The name is the leaderboard name the player chose, else their username. The
/// username is this site's public handle, not a secret: a player who chose no
/// leaderboard name is known by it, here and on the leaderboard
/// (`Leaderboards::player_names`). The owner decided this on 3 December 2026,
/// which is why `checked_display_name` no longer refuses a leaderboard name
/// equal to the username.
///
/// The request is signed with a Nostr key and the signer must hold an account:
/// `NostrAuth` proves control of a key alone, and anyone can make a key, so
/// without the account check this would map any npub to its 5day4cast name for
/// the whole internet. That mapping is the username half of
/// `/api/v1/users/username/login`'s credential pair, so keep the check.
///
/// A Nostr-extension account with no leaderboard name has neither and is left
/// out; the page shows its npub.
pub async fn lookup_player_names(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<NameLookupPayload>,
) -> Result<impl IntoResponse, ApiError> {
    let asking = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    // A signature proves a key, not an account. Players resolve names; a key made
    // for the purpose does not.
    state.users_info.login(asking).await?;

    let mut names = HashMap::new();
    let mut avatars = HashMap::new();
    for (hex, npub) in lookup_keys(&body.pubkeys)? {
        // One read per distinct key, the name and avatar at once. Keyed by the hex
        // the request used, which is what the page's events carry.
        let (name, avatar) = state.users_info.name_and_avatar_by_pubkey(&npub).await?;
        if let Some(avatar) = avatar_images(avatar.as_deref()) {
            avatars.insert(hex.clone(), avatar);
        }
        if let Some(name) = name {
            names.insert(hex, name);
        }
    }
    Ok((StatusCode::OK, Json(NameLookupResponse { names, avatars })))
}

/// The keys a name lookup should resolve, as (hex, `npub`) pairs: each distinct
/// key once, however often it repeats among the messages on screen, and a key
/// that is not 64 hex digits of a curve point dropped rather than refused, so
/// one unreadable author does not cost the page every other name. A request for
/// more than [`MAX_NAME_LOOKUPS`] keys is refused, so this is not a way to read
/// the account table in bulk.
fn lookup_keys(pubkeys: &[String]) -> Result<Vec<(String, String)>, domain::Error> {
    if pubkeys.len() > MAX_NAME_LOOKUPS {
        return Err(domain::Error::BadRequest(format!(
            "Ask for at most {MAX_NAME_LOOKUPS} names at a time"
        )));
    }
    Ok(pubkeys
        .iter()
        .map(|hex| hex.to_ascii_lowercase())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|hex| {
            let pubkey = PublicKey::from_hex(&hex).ok()?;
            // `from_hex` parses 32 bytes and checks no curve, as the comment in
            // coordinator-wasm's `nostr/types.rs` records. No account can hold a
            // key that is not a point, so refuse it here rather than ask the
            // database for a name it cannot have.
            pubkey.xonly().ok()?;
            let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
            Some((hex, npub))
        })
        .collect())
}

/// Set or clear the name the player shows on leaderboards. Signed with the account's Nostr key.
pub async fn set_display_name(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<DisplayNamePayload>,
) -> Result<impl IntoResponse, ApiError> {
    let nostr_pubkey = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    let display_name = checked_display_name(body.display_name.as_deref().unwrap_or_default())
        .map_err(|message| ApiError::from(domain::Error::BadRequest(message)))?;
    state
        .users_info
        .set_display_name(&nostr_pubkey, display_name.clone())
        .await?;
    Ok((
        StatusCode::OK,
        Json(DisplayNameResponse {
            display_name,
            account: account_badge(&state, &nostr_pubkey).await,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarPayload {
    /// Blank or missing clears it.
    #[serde(default)]
    pub avatar: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AvatarResponse {
    pub avatar: Option<String>,
    pub account: Option<AccountBadge>,
}

/// One of the avatars the picker offers (`templates::assets::AVATARS`), or `None` when blank.
fn checked_avatar(avatar: Option<&str>) -> Result<Option<String>, ApiError> {
    match avatar.filter(|id| !id.is_empty()) {
        None => Ok(None),
        Some(id) if assets::avatar(id).is_some() => Ok(Some(id.to_owned())),
        Some(_) => Err(ApiError::from(domain::Error::BadRequest(
            "Pick one of the avatars offered".to_string(),
        ))),
    }
}

/// Saved once the account exists, and never fails the sign-up: the avatar is optional and the
/// Wallet page can set it again.
async fn save_signup_avatar(state: &AppState, nostr_pubkey: &str, avatar: Option<String>) {
    if avatar.is_none() {
        return;
    }
    if let Err(error) = state.users_info.set_avatar(nostr_pubkey, avatar).await {
        error!("the avatar {nostr_pubkey} picked at sign-up was not saved: {error}");
    }
}

/// Set or clear the avatar shown after the player's name. Signed with the account's Nostr key.
pub async fn set_avatar(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<AvatarPayload>,
) -> Result<impl IntoResponse, ApiError> {
    let nostr_pubkey = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    let avatar = checked_avatar(body.avatar.as_deref())?;
    state
        .users_info
        .set_avatar(&nostr_pubkey, avatar.clone())
        .await?;
    Ok((
        StatusCode::OK,
        Json(AvatarResponse {
            avatar,
            account: account_badge(&state, &nostr_pubkey).await,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordChangePayload {
    pub current_auth_key: AuthKey,
    pub new_auth_key: AuthKey,
    pub new_encrypted_nsec: String,
}

pub async fn change_password(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<PasswordChangePayload>,
) -> Result<impl IntoResponse, ApiError> {
    let pubkey_str = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    debug!("password change for user: {}", pubkey_str);

    let user = state.users_info.login(pubkey_str.clone()).await?;

    let password_hash = user.password_hash.as_ref().ok_or_else(|| {
        domain::Error::BadRequest("User does not have password authentication".to_string())
    })?;

    if !verify_auth_key_blocking(body.current_auth_key, Some(password_hash.clone())).await? {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Invalid current password".to_string(),
        )));
    }

    let new_password_hash = hash_auth_key_blocking(body.new_auth_key).await?;
    state
        .users_info
        .update_password(&pubkey_str, new_password_hash, body.new_encrypted_nsec)
        .await?;

    Ok(StatusCode::OK)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgotPasswordRequest {
    pub username: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgotPasswordChallenge {
    pub challenge: String,
}

// Issuance is stateless: anonymous callers cannot fill or evict recovery slots.
// Restarting a process invalidates its outstanding five-minute challenges.
static RESET_CHALLENGE_KEY: LazyLock<[u8; 32]> = LazyLock::new(|| {
    use rand::Rng;
    let mut key = [0u8; 32];
    rand::rng().fill(&mut key);
    key
});
type ResetMac = Blake2bMac<U32>;

fn reset_challenge_mac(username: &str, issued: &str, nonce: &str) -> Option<ResetMac> {
    let mut mac = <ResetMac as KeyInit>::new_from_slice(&*RESET_CHALLENGE_KEY).ok()?;
    mac.update(b"coordinator/password-reset/v1\0");
    mac.update(&(username.len() as u64).to_be_bytes());
    mac.update(username.as_bytes());
    mac.update(issued.as_bytes());
    mac.update(b":");
    mac.update(nonce.as_bytes());
    Some(mac)
}

fn reset_now() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|t| t.as_secs())
}

fn issue_reset_challenge(username: &str, now: u64) -> Option<String> {
    use rand::Rng;
    let mut nonce = [0u8; 32];
    rand::rng().fill(&mut nonce);
    let nonce = hex::encode(nonce);
    let issued = now.to_string();
    let tag = reset_challenge_mac(username, &issued, &nonce)?
        .finalize()
        .into_bytes();
    Some(format!("{issued}:{nonce}:{}", hex::encode(tag)))
}

fn valid_reset_challenge(username: &str, challenge: &str, now: u64) -> bool {
    let mut parts = challenge.split(':');
    let (Some(issued), Some(nonce), Some(tag), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Ok(timestamp) = issued.parse::<u64>() else {
        return false;
    };
    if now < timestamp || now - timestamp >= RESET_CHALLENGE_TTL.as_secs() || nonce.len() != 64 {
        return false;
    }
    let Ok(tag) = hex::decode(tag) else {
        return false;
    };
    reset_challenge_mac(username, issued, nonce).is_some_and(|mac| mac.verify_slice(&tag).is_ok())
}

pub async fn forgot_password_challenge(
    Json(body): Json<ForgotPasswordRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if body.username.is_empty() || body.username.len() > 256 {
        return Err(ApiError::Status(StatusCode::BAD_REQUEST));
    }
    // The response has the same shape for existing and unknown accounts.
    let challenge = reset_now()
        .and_then(|now| issue_reset_challenge(&body.username, now))
        .ok_or(ApiError::Status(StatusCode::SERVICE_UNAVAILABLE))?;
    Ok((StatusCode::OK, Json(ForgotPasswordChallenge { challenge })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgotPasswordReset {
    pub username: String,
    pub challenge: String,
    pub signed_event: String,
    pub new_auth_key: AuthKey,
    pub new_encrypted_nsec: String,
}

pub async fn forgot_password_reset(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<ForgotPasswordReset>,
) -> Result<impl IntoResponse, ApiError> {
    debug!("forgot password reset for: {}", body.username);

    let challenge_valid =
        reset_now().is_some_and(|now| valid_reset_challenge(&body.username, &body.challenge, now));

    if !challenge_valid {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Invalid or expired challenge".to_string(),
        )));
    }

    let nostr_pubkey = match state
        .users_info
        .get_pubkey_by_username(&body.username)
        .await
    {
        Ok(pubkey) => pubkey,
        Err(domain::Error::NotFound(_)) => {
            return Err(ApiError::from(domain::Error::BadRequest(
                "Invalid or expired challenge".to_string(),
            )));
        }
        Err(e) => return Err(ApiError::from(e)),
    };

    let event: Event = serde_json::from_str(&body.signed_event).map_err(|e| {
        error!("Failed to parse signed event: {}", e);
        domain::Error::BadRequest("Invalid signed event format".to_string())
    })?;

    event.verify().map_err(|e| {
        error!("Invalid event signature: {}", e);
        domain::Error::BadRequest("Invalid event signature".to_string())
    })?;

    let event_pubkey = event
        .pubkey
        .to_bech32()
        .unwrap_or_else(|never| match never {});
    if event_pubkey != nostr_pubkey
        || pubkey.to_bech32().unwrap_or_else(|never| match never {}) != nostr_pubkey
    {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Event pubkey does not match account".to_string(),
        )));
    }

    if event.content != body.challenge {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Challenge mismatch in signed event".to_string(),
        )));
    }

    // Admission failure must leave the valid challenge usable.
    let new_password_hash = hash_auth_key_blocking(body.new_auth_key).await?;

    // Verify the account proof and body-bound authorization before consuming the
    // challenge. Claim it atomically so concurrent requests cannot reset twice.
    if !claim_reset_challenge(
        &state.forgot_password_challenges,
        &body.username,
        &body.challenge,
    )
    .await
    {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Invalid or expired challenge".to_string(),
        )));
    }

    state
        .users_info
        .update_password(&nostr_pubkey, new_password_hash, body.new_encrypted_nsec)
        .await?;

    Ok(StatusCode::OK)
}

async fn claim_reset_challenge(
    challenges: &tokio::sync::RwLock<
        std::collections::HashMap<String, (String, std::time::Instant)>,
    >,
    username: &str,
    challenge: &str,
) -> bool {
    let mut challenges = challenges.write().await;
    if !reset_now().is_some_and(|now| valid_reset_challenge(username, challenge, now)) {
        return false;
    }
    challenges.retain(|_, (_, consumed)| consumed.elapsed() < RESET_CHALLENGE_TTL);
    if challenges.contains_key(challenge) || challenges.len() >= MAX_RESET_CHALLENGES {
        return false;
    }
    // Only authenticated account owners can consume storage, after both proofs verify.
    challenges.insert(
        challenge.to_owned(),
        (username.to_owned(), std::time::Instant::now()),
    );
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasskeyCopiesResponse {
    pub nostr_pubkey: String,
    pub user_pubkey_hex: String,
    pub copies: Vec<domain::users::StoredPasskeyCopy>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorePasskeyRequest {
    pub copy: domain::users::StoredPasskeyCopy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryKeySavedResponse {
    pub recovery_key_saved: bool,
}

/// `GET /api/v1/users/passkey/{pubkey}` — readable by public key (hex or `npub`) so a synced
/// passkey on a new device can fetch its sealed `nsec` and unseal it locally in WASM.
pub async fn get_passkey_copies(
    axum::extract::Path(raw_pubkey): axum::extract::Path<String>,
    State(state): State<Arc<AppState>>,
) -> Result<Json<PasskeyCopiesResponse>, ApiError> {
    let pubkey = PublicKey::parse(raw_pubkey.trim())
        .map_err(|_| domain::Error::BadRequest("Invalid public key".into()))?;
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    let copies = state.users_info.get_passkey_copies(&npub).await?;
    if copies.is_empty() {
        return Err(ApiError::from(domain::Error::NotFound(
            "No passkey backup found for this account".into(),
        )));
    }
    Ok(Json(PasskeyCopiesResponse {
        nostr_pubkey: npub,
        user_pubkey_hex: pubkey.to_hex(),
        copies,
    }))
}

/// `POST /api/v1/users/passkey` — NIP-98 signed by the player's Nostr key; stores one passkey's
/// PRF-sealed copy of `nsec` (multiple passkeys per account supported) and queues `<blind>:key`
/// for recovery publishing when enabled.
pub async fn store_passkey_copy(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<StorePasskeyRequest>,
) -> Result<Json<PasskeyCopiesResponse>, ApiError> {
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    let copy = body.copy;
    if copy.v != 1 || copy.cipher != "xchacha20poly1305" {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Unsupported passkey backup format".into(),
        )));
    }
    if copy.credential_id.trim().is_empty() || copy.credential_id.len() > 512 {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Invalid passkey credential ID".into(),
        )));
    }
    if copy.npub.trim() != npub {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Passkey backup npub does not match signed account".into(),
        )));
    }
    if copy.nonce.trim().is_empty()
        || copy.nonce.len() > 64
        || copy.ciphertext.trim().is_empty()
        || copy.ciphertext.len() > 512
        || copy
            .nonce
            .bytes()
            .chain(copy.ciphertext.bytes())
            .any(|b| b.is_ascii_control())
    {
        return Err(ApiError::from(domain::Error::BadRequest(
            "Passkey backup ciphertext or nonce is missing or invalid".into(),
        )));
    }
    if let Some(ref label) = copy.label {
        if label.len() > 128 || label.chars().any(char::is_control) {
            return Err(ApiError::from(domain::Error::BadRequest(
                "Passkey backup label is too long or invalid".into(),
            )));
        }
    }
    let copies = state.users_info.add_passkey_copy(&npub, &copy).await?;

    if let Some(recovery) = &state.recovery {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let record = recovery.key_record(&pubkey, copies.clone());
        let d_tag = recovery.key_d_tag(&pubkey);
        if let Ok(record_json) = serde_json::to_string(&record) {
            let digest = {
                use sha2::{Digest, Sha256};
                hex::encode(Sha256::digest(record_json.as_bytes()))
            };
            if let Ok(event) = recovery.key_event(&pubkey, &record, now) {
                if let Ok(event_json) = serde_json::to_string(&event) {
                    let published_at = recovery.relays().is_empty().then_some(now);
                    let outbox_ev = domain::RecoveryOutboxEvent {
                        d_tag,
                        kind: "key",
                        user_pubkey: Some(pubkey.to_hex()),
                        competition_id: None,
                        content_sha256: digest,
                        event_json,
                        created_at: now,
                    };
                    if let Err(err) = state
                        .coordinator
                        .competition_store
                        .put_recovery_events(vec![outbox_ev], now, published_at)
                        .await
                    {
                        error!("Could not queue passkey recovery record for {npub}: {err}");
                    }
                }
            }
        }
    }

    Ok(Json(PasskeyCopiesResponse {
        nostr_pubkey: npub,
        user_pubkey_hex: pubkey.to_hex(),
        copies,
    }))
}

/// `POST /api/v1/users/recovery-key-saved` — NIP-98 signed; marks that a passkey account has
/// saved its recovery key (Drive backup, password manager, download, or copy) and may now pay
/// for competition entries.
pub async fn mark_recovery_key_saved(
    NostrAuth { pubkey, .. }: NostrAuth,
    State(state): State<Arc<AppState>>,
) -> Result<Json<RecoveryKeySavedResponse>, ApiError> {
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    state.users_info.mark_recovery_key_saved(&npub, now).await?;
    Ok(Json(RecoveryKeySavedResponse {
        recovery_key_saved: true,
    }))
}

#[cfg(test)]
mod display_name_tests {
    use super::*;

    #[test]
    fn a_leaderboard_name_is_short_and_plain() {
        assert_eq!(
            checked_display_name("  Storm   Chaser "),
            Ok(Some("Storm Chaser".to_string()))
        );
        // Blank clears it; the player is then known by their username.
        assert_eq!(checked_display_name("   "), Ok(None));
        for refused in ["ab", "a".repeat(25).as_str(), "_lead", "café", "Npub1abc"] {
            assert!(checked_display_name(refused).is_err(), "{refused}");
        }
    }

    /// The username is this site's public handle, so a player may make it their
    /// leaderboard name. Taking *another* account's name is still refused, by
    /// `UserInfo::set_display_name`.
    #[test]
    fn a_player_may_use_their_own_username_as_their_name() {
        assert_eq!(checked_display_name("alice"), Ok(Some("alice".to_string())));
    }
}

#[cfg(test)]
mod reset_tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn concurrent_password_resets_can_claim_a_challenge_only_once() {
        let challenges = RwLock::new(HashMap::new());
        let challenge = issue_reset_challenge("alice", reset_now().unwrap()).unwrap();
        let (first, second) = tokio::join!(
            claim_reset_challenge(&challenges, "alice", &challenge),
            claim_reset_challenge(&challenges, "alice", &challenge),
        );
        assert_ne!(first, second);
        assert!(!claim_reset_challenge(&challenges, "alice", &challenge).await);
    }

    #[tokio::test]
    async fn issuance_cannot_replace_a_live_challenge_and_proofs_bind_owner_and_expiry() {
        let challenges = RwLock::new(HashMap::new());
        let now = reset_now().unwrap();
        let first = issue_reset_challenge("alice", now).unwrap();
        let second = issue_reset_challenge("alice", now).unwrap();
        let unknown = issue_reset_challenge("missing", now).unwrap();
        assert_eq!(first.len(), unknown.len());
        assert_ne!(first, second);
        assert!(!valid_reset_challenge("bob", &first, now));
        assert!(!valid_reset_challenge("alice", &first, now + 300));
        assert!(!valid_reset_challenge("alice", &first, now - 1));
        assert!(!valid_reset_challenge("alice", &format!("{first}0"), now));
        assert!(!claim_reset_challenge(&challenges, "bob", &first).await);
        assert!(claim_reset_challenge(&challenges, "alice", &first).await);
        assert!(claim_reset_challenge(&challenges, "alice", &second).await);
    }
}

#[cfg(test)]
mod address_check_tests {
    use super::*;
    use crate::infra::{lnurl::PayRequest, lnurl_mock::MockLnurlPay};
    use async_trait::async_trait;
    use bitcoin::Network;
    use lightning_invoice::Bolt11Invoice;

    #[tokio::test]
    async fn an_address_is_kept_only_when_its_provider_makes_an_invoice_for_this_network() {
        let mock = MockLnurlPay::new(Network::Signet);
        let address = check_lightning_address(&mock, "signet", " Player@Mock-Wallet.dev ")
            .await
            .unwrap();
        assert_eq!(address.to_string(), "player@mock-wallet.dev");

        for (raw, error) in [
            ("not an address", "expected user@domain"),
            (
                "unreachable@mock-wallet.dev",
                "Could not reach mock-wallet.dev to check unreachable@mock-wallet.dev",
            ),
            (
                "unknown@mock-wallet.dev",
                "mock-wallet.dev has no Lightning Address unknown@mock-wallet.dev",
            ),
            (
                "no-invoice@mock-wallet.dev",
                "mock-wallet.dev would not make an invoice for no-invoice@mock-wallet.dev",
            ),
            (
                "wrong-network@mock-wallet.dev",
                "wrong-network@mock-wallet.dev receives on a different Bitcoin network. This site pays out on signet",
            ),
        ] {
            let refused = check_lightning_address(&mock, "signet", raw)
                .await
                .unwrap_err();
            assert!(refused.contains(error), "{raw}: {refused}");
        }

        // A signet address on a mainnet coordinator is refused the same way.
        let mainnet = MockLnurlPay::new(Network::Bitcoin);
        let refused = check_lightning_address(&mainnet, "bitcoin", "wrong-network@mock-wallet.dev")
            .await
            .unwrap_err();
        assert!(
            refused.contains("This site pays out on Bitcoin mainnet"),
            "{refused}"
        );
    }

    /// A provider that never answers.
    struct Silent;

    #[async_trait]
    impl LnurlPay for Silent {
        async fn resolve(&self, _: &LightningAddress) -> Result<PayRequest, LnurlError> {
            std::future::pending().await
        }

        async fn request_invoice(
            &self,
            _: &PayRequest,
            _: u64,
        ) -> Result<Bolt11Invoice, LnurlError> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_provider_fails_the_check_within_its_timeout() {
        let refused = check_lightning_address(&Silent, "signet", "slow@mock-wallet.dev")
            .await
            .unwrap_err();
        assert!(
            refused.contains("mock-wallet.dev took too long to answer for slow@mock-wallet.dev"),
            "{refused}"
        );
    }
}

#[cfg(test)]
mod name_lookup_tests {
    use super::*;

    /// Two valid x-only keys: the curve generator and the point 2G.
    const ALICE: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
    const BOB: &str = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";

    #[test]
    fn a_repeated_author_is_resolved_once() {
        let asked = vec![ALICE.to_owned(), BOB.to_owned(), ALICE.to_owned()];
        let keys = lookup_keys(&asked).unwrap();
        assert_eq!(keys.len(), 2, "{keys:?}");
        let hexes: Vec<&str> = keys.iter().map(|(hex, _)| hex.as_str()).collect();
        assert!(hexes.contains(&ALICE) && hexes.contains(&BOB));
        // Each key is paired with the npub the account table is keyed by.
        for (hex, npub) in &keys {
            assert!(npub.starts_with("npub1"), "{npub}");
            assert_eq!(
                npub,
                &PublicKey::from_hex(hex).unwrap().to_bech32().unwrap()
            );
        }
    }

    #[test]
    fn an_unreadable_key_costs_the_page_no_other_name() {
        let asked = vec![
            "not a key".to_owned(),
            ALICE.to_owned(),
            // Right length and valid hex, but not a point on the curve.
            "f".repeat(64),
            // An npub, where the events carry hex.
            "npub1w0rand0m".to_owned(),
            String::new(),
        ];
        let keys = lookup_keys(&asked).unwrap();
        assert_eq!(
            keys.iter().map(|(hex, _)| hex.as_str()).collect::<Vec<_>>(),
            [ALICE]
        );
    }

    #[test]
    fn a_bulk_request_is_refused() {
        let under = vec![ALICE.to_owned(); MAX_NAME_LOOKUPS];
        assert!(lookup_keys(&under).is_ok());
        let over = vec![ALICE.to_owned(); MAX_NAME_LOOKUPS + 1];
        let error = lookup_keys(&over).unwrap_err();
        assert!(
            matches!(&error, domain::Error::BadRequest(message) if message.contains("at most")),
            "{error:?}"
        );
    }
}
