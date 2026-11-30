use axum::{Json, extract::State};
use bytes::Bytes;
use conduwuit::{Err, Result, debug_info, err, utils};
use conduwuit_service::Services;
use lettre::{Address, message::Mailbox};
use ruma::{OwnedClientSecret, OwnedDeviceId, OwnedSessionId, OwnedUserId, UserId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use service::{
	mailer::messages,
	users::{AccountStatus, DeviceToken, HashedPassword},
};

use crate::{Ruma, client::DEVICE_ID_LENGTH, client_ip::ClientIp};

const RANDOM_USER_ID_LENGTH: usize = 10;

#[derive(Debug, Deserialize)]
pub(crate) struct RegistrationEmailRequestTokenRequest {
	pub client_secret: String,
	pub email: String,
	pub send_attempt: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct RegistrationEmailRequestTokenResponse {
	pub sid: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RegistrationEmailSubmitTokenRequest {
	pub client_secret: String,
	pub sid: String,
	pub token: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct RegistrationEmailSubmitTokenResponse {
	pub sid: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RegisterRequest {
	pub email: String,
	pub client_secret: String,
	pub sid: String,
	pub password: String,
	pub username: Option<String>,
	pub device_id: Option<OwnedDeviceId>,
	pub initial_device_display_name: Option<String>,
	#[serde(default)]
	pub inhibit_login: bool,
}

/// # `GET /_matrix/client/v3/register/available`
#[tracing::instrument(skip_all, fields(%client), name = "register_available", level = "info")]
pub(crate) async fn get_register_available_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<ruma::api::client::account::get_username_availability::v3::Request>,
) -> Result<ruma::api::client::account::get_username_availability::v3::Response> {
	let user_id =
		match UserId::parse_with_server_name(&body.username, services.globals.server_name()) {
			| Ok(user_id) => {
				if let Err(e) = user_id.validate_strict() {
					return Err!(Request(InvalidUsername(debug_warn!(
						"Username {} contains disallowed characters or spaces: {e}",
						body.username
					))));
				}

				user_id
			},
			| Err(e) => {
				return Err!(Request(InvalidUsername(debug_warn!(
					"Username {} is not valid: {e}",
					body.username
				))));
			},
		};

	let lowercased_user_id = UserId::parse_with_server_name(
		body.username.to_lowercase(),
		services.globals.server_name(),
	)
	.unwrap();

	if user_record_exists(&services, &user_id).await
		|| user_record_exists(&services, &lowercased_user_id).await
	{
		return Err!(Request(UserInUse("User ID is not available.")));
	}

	Ok(ruma::api::client::account::get_username_availability::v3::Response::new(true))
}

/// # `POST /_matrix/client/v3/register/email/requestToken`
///
/// Request a verification code for a new account.
pub(crate) async fn request_registration_token_via_email_route(
	State(services): State<crate::State>,
	body: Bytes,
) -> Result<Json<RegistrationEmailRequestTokenResponse>> {
	let body: RegistrationEmailRequestTokenRequest = serde_json::from_slice(&body)
		.map_err(|e| err!(Request(BadJson("Invalid JSON body: {e}"))))?;

	if !services.config.allow_registration && !services.firstrun.is_first_run() {
		return Err!(Request(Forbidden(
			"This server is not accepting registrations at this time."
		)));
	}

	if !services.threepid.email_requirement().may_change() {
		return Err!(Request(Forbidden("Email verification is unavailable.")));
	}

	let client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;

	let Ok(email) = Address::try_from(body.email.clone()) else {
		return Err!(Request(InvalidParam("Invalid email address.")));
	};

	if services
		.threepid
		.get_localpart_for_email(<Address as AsRef<str>>::as_ref(&email))
		.await
		.is_some()
	{
		return Err!(Request(ThreepidInUse("This email address is already in use.")));
	}

	let session = services
		.threepid
		.send_validation_code_email(
			Mailbox::new(None, email),
			|verification_code| messages::NewAccountCode { verification_code },
			&client_secret,
			body.send_attempt,
		)
		.await?;

	Ok(Json(RegistrationEmailRequestTokenResponse { sid: session.to_string() }))
}

/// # `POST /_matrix/client/v3/register/email/submitToken`
///
/// Validate a registration email code.
pub(crate) async fn submit_registration_token_via_email_route(
	State(services): State<crate::State>,
	body: Bytes,
) -> Result<Json<RegistrationEmailSubmitTokenResponse>> {
	let body: RegistrationEmailSubmitTokenRequest = serde_json::from_slice(&body)
		.map_err(|e| err!(Request(BadJson("Invalid JSON body: {e}"))))?;

	services
		.threepid
		.try_validate_session(
			&body
				.sid
				.parse::<OwnedSessionId>()
				.map_err(|_| err!(Request(InvalidParam("Invalid sid"))))?,
			&body.token,
		)
		.await
		.map_err(|message| err!(Request(ThreepidAuthFailed("{message}"))))?;

	Ok(Json(RegistrationEmailSubmitTokenResponse { sid: body.sid }))
}

fn parse_registration_email(
	submitted_email: String,
	username: Option<String>,
) -> Result<(String, Option<String>)> {
	let Ok(email_address) = Address::try_from(submitted_email.clone()) else {
		return Err!(Request(InvalidParam("Invalid email address.")));
	};

	let supplied_username = username.or_else(|| {
		let localpart = email_address.user();
		if !localpart.is_empty() {
			Some(localpart.to_owned())
		} else {
			None
		}
	});

	Ok((submitted_email, supplied_username))
}

/// # `POST /_matrix/client/v3/register`
///
/// Create an account after the email address has already been verified.
#[tracing::instrument(skip_all, fields(%client), name = "register", level = "info")]
pub(crate) async fn register_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	Json(body): Json<Value>,
) -> Result<Json<Value>> {
	let body: RegisterRequest = serde_json::from_value(body)
		.map_err(|e| err!(Request(BadJson("Invalid JSON body: {e}"))))?;

	if !services.config.allow_registration && !services.firstrun.is_first_run() {
		return Err!(Request(Forbidden(
			"This server is not accepting registrations at this time."
		)));
	}

	if !services.threepid.email_requirement().may_change() {
		return Err!(Request(Forbidden("Email verification is unavailable.")));
	}

	let client_secret = body
		.client_secret
		.parse::<OwnedClientSecret>()
		.map_err(|_| err!(Request(InvalidParam("Invalid client_secret"))))?;
	let sid = body
		.sid
		.parse::<OwnedSessionId>()
		.map_err(|_| err!(Request(InvalidParam("Invalid sid"))))?;
	let password = body.password.clone();
	let username = body.username.clone();
	let device_id = body.device_id.clone();
	let initial_device_display_name = body.initial_device_display_name.clone();
	let inhibit_login = body.inhibit_login;
	let (submitted_email, supplied_username) =
		parse_registration_email(body.email.clone(), username)?;

	if services
		.threepid
		.get_localpart_for_email(submitted_email.as_str())
		.await
		.is_some()
	{
		return Err!(Request(ThreepidInUse("This email address is already in use.")));
	}

	let emergency_mode_enabled = services.config.emergency_password.is_some();

	let user_id = determine_registration_user_id(
		&services,
		supplied_username,
		false,
		emergency_mode_enabled,
	)
	.await?;

	if services.appservice.is_exclusive_user_id(&user_id) && !emergency_mode_enabled {
		return Err!(Request(Exclusive("Username is reserved by an appservice.")));
	}

	let email = services
		.threepid
		.consume_valid_session(&sid, &client_secret)
		.await
		.map_err(|message| err!(Request(ThreepidAuthFailed("{message}"))))?;
	let email = email.to_string();

	if email.trim().to_lowercase() != submitted_email.trim().to_lowercase() {
		return Err!(Request(ThreepidAuthFailed(
			"Verification email does not match the supplied address"
		)));
	}

	let email_address = Address::try_from(email)
		.map_err(|_| err!(Request(InvalidParam("Invalid email address."))))?;
	// Display name (empty suffix by default), push rules, first-user admin and
	// optional suspend-on-register live in create_local_account. Email is
	// attached afterwards so a raced address stays a hard error.
	services
		.users
		.create_local_account(
			&user_id,
			Some(HashedPassword::new(&password)?),
			None,
			Some(&client),
			initial_device_display_name.as_deref(),
		)
		.await?;
	services
		.threepid
		.associate_localpart_email(user_id.localpart(), &email_address)
		.await?;

	let (token, device) = if !inhibit_login {
		let device_id =
			device_id.unwrap_or_else(|| utils::random_string(DEVICE_ID_LENGTH).into());
		let access_token = DeviceToken::new_random();
		let token = access_token.clone().into_token();

		services
			.users
			.create_device(
				&user_id,
				Some(device_id.clone()),
				Some(access_token),
				initial_device_display_name,
				Some(client.to_string()),
			)
			.await?;
		debug_info!(%user_id, %device_id, "User account was created");
		(Some(token), Some(device_id))
	} else {
		(None, None)
	};

	Ok(Json(json!({
		"access_token": token,
		"user_id": user_id,
		"device_id": device,
		"refresh_token": null,
		"expires_in": null,
	})))
}

async fn determine_registration_user_id(
	services: &Services,
	supplied_username: Option<String>,
	_guest: bool,
	emergency_mode_enabled: bool,
) -> Result<OwnedUserId> {
	if let Some(supplied_username) = supplied_username {
		if services
			.globals
			.forbidden_usernames()
			.is_match(&supplied_username)
			&& !emergency_mode_enabled
		{
			return Err!(Request(Forbidden("Username is forbidden")));
		}

		let user_id = match UserId::parse_with_server_name(
			&supplied_username,
			services.globals.server_name(),
		) {
			| Ok(user_id) => {
				if let Err(e) = user_id.validate_strict() {
					if !emergency_mode_enabled {
						return Err!(Request(InvalidUsername(debug_warn!(
							"Username {supplied_username} contains disallowed characters or \
							 spaces: {e}"
						))));
					}
				}

				if !services.globals.user_is_local(&user_id) {
					return Err!(Request(InvalidUsername(
						"Username {supplied_username} is not local to this server"
					)));
				}

				user_id
			},
			| Err(e) => {
				return Err!(Request(InvalidUsername(debug_warn!(
					"Username {supplied_username} is not valid: {e}"
				))));
			},
		};

		let lowercased_user_id = UserId::parse_with_server_name(
			supplied_username.to_lowercase(),
			services.globals.server_name(),
		)
		.unwrap();

		if user_record_exists(services, &user_id).await
			|| user_record_exists(services, &lowercased_user_id).await
		{
			return Err!(Request(UserInUse("User ID is not available.")));
		}

		Ok(lowercased_user_id)
	} else {
		loop {
			let user_id = UserId::parse_with_server_name(
				utils::random_string(RANDOM_USER_ID_LENGTH).to_lowercase(),
				services.globals.server_name(),
			)
			.unwrap();

			if !user_record_exists(services, &user_id).await {
				break Ok(user_id);
			}
		}
	}
}

async fn user_record_exists(services: &Services, user_id: &UserId) -> bool {
	!matches!(services.users.status(user_id).await, AccountStatus::NotFound)
}
