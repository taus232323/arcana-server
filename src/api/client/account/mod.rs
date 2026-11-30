use axum::{Json, extract::State};
use conduwuit::{
	Err, Error, Result, err, info,
	pdu::PartialPdu,
	utils::{ReadyExt, stream::BroadbandExt},
};
use conduwuit_service::Services;
use futures::{FutureExt, StreamExt};
use http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use lettre::{Address, message::Mailbox};
use ruma::{
	OwnedClientSecret, OwnedDeviceId, OwnedRoomId, OwnedSessionId, OwnedUserId, UserId,
	api::{
		client::{
			account::{
				ThirdPartyIdRemovalStatus, change_password, check_registration_token_validity,
				deactivate, get_username_availability, whoami,
			},
			uiaa::{AuthFlow, AuthType},
		},
		error::{ErrorKind, UnknownTokenErrorData},
	},
	assign,
	events::room::{
		member::{MembershipState, RoomMemberEventContent},
		power_levels::RoomPowerLevelsEventContent,
	},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use service::{
	mailer::messages,
	uiaa::UiaaInitiator,
	users::{AccessTokenStatus, HashedPassword},
};

use crate::{Ruma, router::ClientIdentity};

pub(crate) mod register;
pub(crate) mod threepid;

/// # `GET /_matrix/client/v3/register/available`
///
/// Checks if a username is valid and available on this server.
///
/// Conditions for returning true:
/// - The user id is not historical
/// - The server name of the user id matches this server
/// - No user or appservice on this server already claimed this username
///
/// Note: This will not reserve the username, so the username might become
/// invalid when trying to register
#[tracing::instrument(skip_all, name = "register_available", level = "info")]
pub(crate) async fn get_register_available_route(
	State(services): State<crate::State>,
	body: Ruma<get_username_availability::v3::Request>,
) -> Result<get_username_availability::v3::Response> {
	let _ = services
		.users
		.determine_registration_user_id(
			Some(body.username.clone()),
			None,
			body.identity
				.as_ref()
				.and_then(ClientIdentity::appservice_info),
		)
		.await?;

	Ok(get_username_availability::v3::Response::new(true))
}

/// # `POST /_matrix/client/r0/account/password`
///
/// Changes the password of this account.
///
/// - Requires UIAA to verify user password
/// - Changes the password of the sender user
/// - The password hash is calculated using argon2 with 32 character salt, the
///   plain password is
/// not saved
///
/// If logout_devices is true it does the following for each device except the
/// sender device:
/// - Invalidates access token
/// - Deletes device metadata (device id, device display name, last seen ip,
///   last seen ts)
/// - Forgets to-device events
/// - Triggers device list updates
#[tracing::instrument(skip_all, name = "change_password", level = "info")]
pub(crate) async fn change_password_route(
	State(services): State<crate::State>,
	body: Ruma<change_password::v3::Request>,
) -> Result<change_password::v3::Response> {
	let sender_user = if let Some(identity) = body.identity.as_ref() {
		let sender_user = identity.expect_sender_user()?;

		services
			.uiaa
			.authenticate(
				&body.auth,
				vec![AuthFlow::new(vec![AuthType::Password])],
				Box::default(),
				Some(UiaaInitiator::new(sender_user, identity.sender_device())),
			)
			.await?;

		sender_user.to_owned()
	} else {
		return Err!(Request(Forbidden(
			"Password reset uses /_matrix/client/v3/account/password/email/*"
		)));
	};

	services
		.users
		.set_password(&sender_user, HashedPassword::new(&body.new_password)?)
		.await?;

	if body.logout_devices {
		// Logout all devices except the current one
		services
			.users
			.all_device_ids(&sender_user)
			.ready_filter(|id| {
				body.identity
					.as_ref()
					.and_then(|identity| identity.sender_device())
					.is_none_or(|sender_device| sender_device != *id)
			})
			.for_each(async |id| services.users.remove_device(&sender_user, &id).await)
			.await;

		// Remove all pushers except the ones associated with this session
		services
			.pusher
			.get_pushkeys(&sender_user)
			.broad_filter_map(async |pushkey| {
				services
					.pusher
					.get_pusher_device(&pushkey)
					.await
					.ok()
					.as_ref()
					.is_some_and(|pusher_device| {
						body.identity
							.as_ref()
							.and_then(|identity| identity.sender_device())
							.is_none_or(|sender_device| sender_device != *pusher_device)
					})
					.then_some(pushkey)
			})
			.for_each(async |pushkey| {
				services.pusher.delete_pusher(&sender_user, &pushkey).await;
			})
			.await;
	}

	info!("User {} changed their password.", &sender_user);

	if services.server.config.admin_room_notices {
		services
			.admin
			.notice(&format!("User {sender_user} changed their password."))
			.await;
	}

	Ok(change_password::v3::Response::new())
}

#[derive(Debug, Deserialize)]
pub(crate) struct PasswordResetEmailRequestTokenRequest {
	/// Linked email **or** login (localpart / MXID on this server).
	pub email: String,
	pub client_secret: String,
	pub send_attempt: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct PasswordResetEmailRequestTokenResponse {
	pub sid: String,
	/// Resolved mailbox the code was sent to (so clients can show it after a
	/// login was entered).
	pub email: String,
}

/// # `POST /_matrix/client/v3/account/password/email/requestToken`
///
/// Requests a validation email for the purpose of resetting a user's password.
///
/// Arcana: `email` may be a real address **or** a localpart / MXID; the server
/// resolves the associated mailbox the same way login does.
pub(crate) async fn request_password_change_token_via_email_route(
	State(services): State<crate::State>,
	Json(body): Json<PasswordResetEmailRequestTokenRequest>,
) -> Result<Json<PasswordResetEmailRequestTokenResponse>> {
	let client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;

	let email = email_for_password_reset(&services, &body.email).await?;

	let session = services
		.threepid
		.send_validation_code_email(
			Mailbox::new(None, email.clone()),
			|verification_code| messages::PasswordReset { verification_code },
			&client_secret,
			body.send_attempt,
		)
		.await?;

	Ok(Json(PasswordResetEmailRequestTokenResponse {
		sid: session.to_string(),
		email: <Address as AsRef<str>>::as_ref(&email).to_owned(),
	}))
}

/// Resolve a password-reset identifier to the account mailbox.
///
/// Accepts a linked email, a localpart, or a full MXID on this server.
async fn email_for_password_reset(services: &Services, identifier: &str) -> Result<Address> {
	let identifier = identifier.trim();
	if identifier.is_empty() {
		return Err!(Request(InvalidParam("Email or login is required")));
	}

	if let Ok(email) = Address::try_from(identifier.to_owned()) {
		if services
			.threepid
			.get_localpart_for_email(<Address as AsRef<str>>::as_ref(&email))
			.await
			.is_none()
		{
			return Err!(Request(ThreepidNotFound(
				"No account is associated with this email address"
			)));
		}
		return Ok(email);
	}

	let localpart = if let Ok(user_id) =
		UserId::parse_with_server_name(identifier, services.globals.server_name())
	{
		user_id.localpart().to_owned()
	} else {
		return Err!(Request(InvalidParam("Email or login not recognized")));
	};

	let lowercased = localpart.to_lowercase();
	if let Some(email) = services.threepid.get_email_for_localpart(&lowercased).await {
		return Ok(email);
	}
	if lowercased != localpart {
		if let Some(email) = services.threepid.get_email_for_localpart(&localpart).await {
			return Ok(email);
		}
	}

	Err!(Request(ThreepidNotFound("No account is associated with this login")))
}

#[derive(Debug, Deserialize)]
pub(crate) struct PasswordChangeSubmitTokenRequest {
	pub client_secret: String,
	pub sid: String,
	pub token: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct PasswordChangeSubmitTokenResponse {
	pub sid: String,
}

/// # `POST /_matrix/client/v3/account/password/email/submitToken`
///
/// Validates the code sent for password reset.
pub(crate) async fn submit_password_change_token_via_email_route(
	State(services): State<crate::State>,
	Json(body): Json<PasswordChangeSubmitTokenRequest>,
) -> Result<Json<PasswordChangeSubmitTokenResponse>> {
	let _client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;
	let sid = body
		.sid
		.parse::<OwnedSessionId>()
		.map_err(|_| err!(Request(InvalidParam("Invalid sid"))))?;

	services
		.threepid
		.try_validate_session(&sid, &body.token)
		.await
		.map_err(|message| err!(Request(ThreepidAuthFailed("{message}"))))?;

	Ok(Json(PasswordChangeSubmitTokenResponse { sid: body.sid }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct PasswordResetRequest {
	pub client_secret: String,
	pub sid: String,
	#[serde(alias = "password")]
	pub new_password: String,
	#[serde(default)]
	pub logout_devices: bool,
}

/// # `POST /_matrix/client/v3/account/password/email/reset`
///
/// Sets a new password after the email code has been validated.
pub(crate) async fn reset_password_via_email_route(
	State(services): State<crate::State>,
	Json(body): Json<PasswordResetRequest>,
) -> Result<Json<serde_json::Value>> {
	let client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;
	let sid = body
		.sid
		.parse::<OwnedSessionId>()
		.map_err(|_| err!(Request(InvalidParam("Invalid sid"))))?;

	let email = services
		.threepid
		.consume_valid_session(&sid, &client_secret)
		.await
		.map_err(|message| err!(Request(ThreepidAuthFailed("{message}"))))?;

	let Some(localpart) = services
		.threepid
		.get_localpart_for_email(<Address as AsRef<str>>::as_ref(&email))
		.await
	else {
		return Err!(Request(Forbidden("This account is not associated with a user.")));
	};

	let sender_user = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.set_password(&sender_user, HashedPassword::new(&body.new_password)?)
		.await?;

	if body.logout_devices {
		services
			.users
			.all_device_ids(&sender_user)
			.for_each(async |device_id| {
				services.users.remove_device(&sender_user, &device_id).await;
			})
			.await;

		services
			.pusher
			.get_pushkeys(&sender_user)
			.for_each(async |pushkey| {
				services.pusher.delete_pusher(&sender_user, &pushkey).await;
			})
			.await;
	}

	info!("User {} reset their password.", &sender_user);

	if services.server.config.admin_room_notices {
		services
			.admin
			.notice(&format!("User {} reset their password.", &sender_user))
			.await;
	}

	Ok(Json(json!({})))
}

#[derive(Debug, Deserialize)]
pub(crate) struct PasswordChangeEmailRequestTokenRequest {
	pub client_secret: String,
	pub send_attempt: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct PasswordChangeEmailRequestTokenResponse {
	pub sid: String,
	pub email: String,
}

/// # `POST /_matrix/client/v3/account/password/email/change/requestToken`
///
/// Requests an email code for an authenticated password change.
pub(crate) async fn request_authenticated_password_change_token_via_email_route(
	State(services): State<crate::State>,
	headers: HeaderMap,
	Json(body): Json<PasswordChangeEmailRequestTokenRequest>,
) -> Result<Json<PasswordChangeEmailRequestTokenResponse>> {
	let (sender_user, _) = authenticated_user(&services, &headers).await?;
	let client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;
	let email = services
		.threepid
		.get_email_for_localpart(sender_user.localpart())
		.await
		.ok_or_else(|| {
			err!(Request(Forbidden("This account does not have an email address.")))
		})?;
	let session = services
		.threepid
		.send_validation_code_email(
			Mailbox::new(None, email.clone()),
			|verification_code| messages::PasswordChange { verification_code },
			&client_secret,
			body.send_attempt,
		)
		.await?;

	Ok(Json(PasswordChangeEmailRequestTokenResponse {
		sid: session.to_string(),
		email: <Address as AsRef<str>>::as_ref(&email).to_owned(),
	}))
}

#[derive(Debug, Deserialize)]
pub(crate) struct PasswordChangeEmailSubmitTokenRequest {
	pub client_secret: String,
	pub sid: String,
	pub token: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct PasswordChangeEmailSubmitTokenResponse {
	pub sid: String,
}

/// # `POST /_matrix/client/v3/account/password/email/change/submitToken`
///
/// Validates the email code for an authenticated password change.
pub(crate) async fn submit_authenticated_password_change_token_via_email_route(
	State(services): State<crate::State>,
	headers: HeaderMap,
	Json(body): Json<PasswordChangeEmailSubmitTokenRequest>,
) -> Result<Json<PasswordChangeEmailSubmitTokenResponse>> {
	let (sender_user, _) = authenticated_user(&services, &headers).await?;
	let client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;
	let sid = body
		.sid
		.parse::<OwnedSessionId>()
		.map_err(|_| err!(Request(InvalidParam("Invalid sid"))))?;

	services
		.threepid
		.try_validate_session(&sid, &body.token)
		.await
		.map_err(|message| err!(Request(ThreepidAuthFailed("{message}"))))?;

	let session = services
		.threepid
		.get_valid_session(&sid, &client_secret)
		.map_err(|message| err!(Request(ThreepidAuthFailed("{message}"))))?;
	let account_email = services
		.threepid
		.get_email_for_localpart(sender_user.localpart())
		.await
		.ok_or_else(|| {
			err!(Request(Forbidden("This account does not have an email address.")))
		})?;
	if session.email != account_email {
		return Err!(Request(Forbidden("This validation session belongs to another account.")));
	}

	Ok(Json(PasswordChangeEmailSubmitTokenResponse { sid: body.sid }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct PasswordChangeEmailRequest {
	pub client_secret: String,
	pub sid: String,
	#[serde(alias = "password")]
	pub new_password: String,
	#[serde(default)]
	pub logout_devices: bool,
}

/// # `POST /_matrix/client/v3/account/password/email/change`
///
/// Changes the authenticated user's password after email-code validation.
pub(crate) async fn change_password_via_email_route(
	State(services): State<crate::State>,
	headers: HeaderMap,
	Json(body): Json<PasswordChangeEmailRequest>,
) -> Result<Json<serde_json::Value>> {
	let (sender_user, sender_device) = authenticated_user(&services, &headers).await?;
	let client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;
	let sid = body
		.sid
		.parse::<OwnedSessionId>()
		.map_err(|_| err!(Request(InvalidParam("Invalid sid"))))?;
	let password_hash = HashedPassword::new(&body.new_password)?;
	let email = services
		.threepid
		.consume_valid_session(&sid, &client_secret)
		.await
		.map_err(|message| err!(Request(ThreepidAuthFailed("{message}"))))?;
	let account_email = services
		.threepid
		.get_email_for_localpart(sender_user.localpart())
		.await
		.ok_or_else(|| {
			err!(Request(Forbidden("This account does not have an email address.")))
		})?;
	if email != account_email {
		return Err!(Request(Forbidden("This validation session belongs to another account.")));
	}

	services
		.users
		.set_password(&sender_user, password_hash)
		.await?;

	if body.logout_devices {
		services
			.users
			.all_device_ids(&sender_user)
			.ready_filter(|id| id != &sender_device)
			.for_each(async |device_id| {
				services.users.remove_device(&sender_user, &device_id).await;
			})
			.await;

		services
			.pusher
			.get_pushkeys(&sender_user)
			.broad_filter_map(async |pushkey| {
				services
					.pusher
					.get_pusher_device(&pushkey)
					.await
					.ok()
					.as_ref()
					.is_some_and(|pusher_device| pusher_device != &sender_device)
					.then_some(pushkey)
			})
			.for_each(async |pushkey| {
				services.pusher.delete_pusher(&sender_user, &pushkey).await;
			})
			.await;
	}

	info!("User {} changed their password with email confirmation.", &sender_user);
	if services.server.config.admin_room_notices {
		services
			.admin
			.notice(&format!("User {sender_user} changed their password."))
			.await;
	}

	Ok(Json(json!({})))
}

async fn authenticated_user(
	services: &Services,
	headers: &HeaderMap,
) -> Result<(OwnedUserId, OwnedDeviceId)> {
	let value = headers
		.get(AUTHORIZATION)
		.and_then(|value| value.to_str().ok())
		.ok_or_else(|| err!(Request(MissingToken("Missing access token."))))?;
	let token = value
		.strip_prefix("Bearer ")
		.ok_or_else(|| err!(Request(MissingToken("Missing access token."))))?;
	let Some((user_id, device_id, status)) = services.users.find_from_token(token).await else {
		return Err(Error::Request(
			ErrorKind::UnknownToken(UnknownTokenErrorData::new()),
			"Invalid access token.".into(),
			StatusCode::UNAUTHORIZED,
		));
	};
	if matches!(status, AccessTokenStatus::Expired) {
		return Err(Error::Request(
			ErrorKind::UnknownToken(UnknownTokenErrorData::new()),
			"Invalid access token.".into(),
			StatusCode::UNAUTHORIZED,
		));
	}
	if services.users.is_locked(&user_id).await? {
		return Err!(Request(UserLocked("Your account is locked.")));
	}

	Ok((user_id, device_id))
}

/// # `GET /_matrix/client/v3/account/whoami`
///
/// Get `user_id` of the sender user.
///
/// Note: Also works for Application Services
pub(crate) async fn whoami_route(
	State(_): State<crate::State>,
	body: Ruma<whoami::v3::Request>,
) -> Result<whoami::v3::Response> {
	Ok(
		assign!(whoami::v3::Response::new(body.identity.expect_sender_user()?.to_owned(), false), {
			device_id: body.identity.sender_device().map(ToOwned::to_owned),
		}),
	)
}

/// # `POST /_matrix/client/r0/account/deactivate`
///
/// Deactivate sender user account.
///
/// - Leaves all rooms and rejects all invitations
/// - Invalidates all access tokens
/// - Deletes all device metadata (device id, device display name, last seen ip,
///   last seen ts)
/// - Forgets all to-device events
/// - Triggers device list updates
/// - Removes ability to log in again
#[tracing::instrument(skip_all, name = "deactivate", level = "info")]
pub(crate) async fn deactivate_route(
	State(services): State<crate::State>,
	body: Ruma<deactivate::v3::Request>,
) -> Result<deactivate::v3::Response> {
	// Authentication for this endpoint is technically optional,
	// but we require the user to be logged in
	let identity = body
		.identity
		.as_ref()
		.ok_or_else(|| err!(Request(MissingToken("Missing access token."))))?;

	let sender_user = identity.expect_sender_user()?;

	if !services.config.allow_deactivation {
		return Err!(Request(Forbidden(
			"You may not deactivate your own account. Contact your server's administrator for \
			 assistance."
		)));
	}

	// Prompt the user to confirm with their password using UIAA
	let _ = services
		.uiaa
		.authenticate_password(&body.auth, sender_user, identity.sender_device(), None)
		.await?;

	// Remove profile pictures and display name
	let all_joined_rooms: Vec<OwnedRoomId> = services
		.rooms
		.state_cache
		.rooms_joined(sender_user)
		.map(Into::into)
		.collect()
		.await;

	full_user_deactivate(&services, sender_user, &all_joined_rooms)
		.boxed()
		.await?;

	info!("User {sender_user} deactivated their account.");

	if services.server.config.admin_room_notices {
		services
			.admin
			.notice(&format!("User {sender_user} deactivated their account."))
			.await;
	}

	Ok(deactivate::v3::Response::new(ThirdPartyIdRemovalStatus::Success))
}

/// # `GET /_matrix/client/v1/register/m.login.registration_token/validity`
///
/// Checks if the provided registration token is valid at the time of checking.
pub(crate) async fn check_registration_token_validity(
	State(services): State<crate::State>,
	body: Ruma<check_registration_token_validity::v1::Request>,
) -> Result<check_registration_token_validity::v1::Response> {
	// TODO: ratelimit this pretty heavily

	let valid = services
		.registration_tokens
		.validate_token(body.token.clone())
		.await
		.is_some();

	Ok(check_registration_token_validity::v1::Response::new(valid))
}

/// Runs through all the deactivation steps:
///
/// - Mark as deactivated
/// - Removing all profile data
/// - Leaving all rooms (and forgets all of them)
pub async fn full_user_deactivate(
	services: &Services,
	user_id: &UserId,
	all_joined_rooms: &[OwnedRoomId],
) -> Result<()> {
	services.users.deactivate_account(user_id).await.ok();

	if services.globals.user_is_local(user_id) {
		let _ = services
			.threepid
			.disassociate_localpart_email(user_id.localpart())
			.await;
	}

	services.users.clear_profile(user_id).await;

	services
		.pusher
		.get_pushkeys(user_id)
		.for_each(async |pushkey| {
			services.pusher.delete_pusher(user_id, &pushkey).await;
		})
		.await;

	// TODO: Rescind all user invites

	let mut pdu_queue: Vec<(PartialPdu, &OwnedRoomId)> = Vec::new();

	for room_id in all_joined_rooms {
		let room_power_levels = services
			.rooms
			.state_accessor
			.get_room_power_levels(room_id)
			.await;

		let user_can_demote_self =
			room_power_levels.user_can_change_user_power_level(user_id, user_id);

		if user_can_demote_self
			&& let Ok(mut power_levels_content) =
				RoomPowerLevelsEventContent::try_from(room_power_levels)
		{
			power_levels_content.users.remove(user_id);
			let pl_evt = PartialPdu::state(String::new(), &power_levels_content);
			pdu_queue.push((pl_evt, room_id));
		}

		// Leave the room
		pdu_queue.push((
			PartialPdu::state(
				user_id.to_string(),
				&RoomMemberEventContent::new(MembershipState::Leave),
			),
			room_id,
		));

		// TODO: Redact all messages sent by the user in the room
	}

	for (pdu, room_id) in pdu_queue {
		let state_lock = services.rooms.state.mutex.lock(room_id.as_str()).await;

		let _ = services
			.rooms
			.timeline
			.build_and_append_pdu(pdu, user_id, Some(room_id.as_ref()), &state_lock)
			.await;
	}

	for room_id in all_joined_rooms {
		services.rooms.state_cache.forget(room_id, user_id);
	}

	Ok(())
}
