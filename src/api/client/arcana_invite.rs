use axum::{
	Json,
	extract::{Path, Query, State},
	http::header::AUTHORIZATION,
};
use conduwuit::{Err, Error, Result};
use conduwuit_service::{
	admin::create_or_get_direct_room, invites::INVITE_WEB_PATH, users::AccessTokenStatus,
};
use http::{HeaderMap, StatusCode};
use ruma::{
	OwnedUserId,
	api::error::{ErrorKind, UnknownTokenErrorData},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub(crate) struct ArcanaInviteAcceptQuery {
	access_token: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcanaInviteResponse {
	token: String,
	kind: Option<String>,
	inviter: Option<ArcanaInviteIdentityResponse>,
	target: Option<ArcanaInviteIdentityResponse>,
	room: Option<ArcanaInviteRoomResponse>,
	web_url: Option<String>,
	expires_at: Option<String>,
	used: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcanaInviteIdentityResponse {
	user_id: Option<String>,
	display_name: Option<String>,
	avatar_url: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcanaInviteRoomResponse {
	room_id: Option<String>,
	room_name: Option<String>,
	is_dm: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcanaInviteAcceptResponse {
	room_id: String,
	is_new: Option<bool>,
	open_room: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcanaInviteRevokeResponse {
	revoked: bool,
}

pub(crate) async fn create_invite(
	State(services): State<crate::State>,
	headers: HeaderMap,
) -> Result<Json<ArcanaInviteResponse>> {
	let Some(access_token) = bearer_token(&headers).map(str::to_owned) else {
		return Err!(Request(MissingToken("Missing access token.")));
	};

	let sender_user = user_from_access_token(&services, &access_token).await?;

	if services.users.is_suspended(&sender_user).await? {
		return Err!(Request(UserSuspended("You cannot perform this action while suspended.")));
	}

	let token = services.invites.issue_token(sender_user).await?;

	let response = invite_response(&services, token).await?;
	Ok(Json(response))
}

pub(crate) async fn get_invite(
	State(services): State<crate::State>,
	Path(token): Path<String>,
) -> Result<Json<ArcanaInviteResponse>> {
	let Some(token) = services.invites.check_token(&token).await else {
		return Err!(Request(NotFound("Invite token not found.")));
	};
	Ok(Json(invite_response(&services, token).await?))
}

pub(crate) async fn accept_invite(
	State(services): State<crate::State>,
	headers: HeaderMap,
	Path(token): Path<String>,
	Query(query): Query<ArcanaInviteAcceptQuery>,
) -> Result<Json<ArcanaInviteAcceptResponse>> {
	let Some(token) = services.invites.check_token(&token).await else {
		return Err!(Request(NotFound("Invite token not found.")));
	};

	let Some(access_token) = query
		.access_token
		.or_else(|| bearer_token(&headers).map(str::to_owned))
	else {
		return Err!(Request(MissingToken("Missing access token.")));
	};

	let sender_user = user_from_access_token(&services, &access_token).await?;

	if sender_user == token.info.inviter {
		return Err!(Request(Forbidden("This invite cannot be accepted by the inviter.")));
	}

	let room_id = if let Some(room_id) = token.info.room_id.clone() {
		room_id
	} else {
		create_or_get_direct_room(&services, &token.info.inviter, &sender_user).await?
	};

	let was_joined = services
		.rooms
		.state_cache
		.is_joined(&sender_user, &room_id)
		.await;

	if !was_joined {
		services
			.rooms
			.membership
			.join_room(&sender_user, &room_id, Some("Accepted invite".to_owned()), &[])
			.await?;
	}

	services.invites.mark_token_used(&token.token).await;

	Ok(Json(ArcanaInviteAcceptResponse {
		room_id: room_id.to_string(),
		is_new: Some(!was_joined),
		open_room: Some(true),
	}))
}

pub(crate) async fn revoke_invite(
	State(services): State<crate::State>,
	headers: HeaderMap,
	Path(token): Path<String>,
) -> Result<Json<ArcanaInviteRevokeResponse>> {
	let Some(access_token) = bearer_token(&headers).map(str::to_owned) else {
		return Err!(Request(MissingToken("Missing access token.")));
	};

	let sender_user = user_from_access_token(&services, &access_token).await?;

	let Some(existing) = services.invites.check_token(&token).await else {
		return Err!(Request(NotFound("Invite token not found.")));
	};

	if sender_user != existing.info.inviter {
		return Err!(Request(Forbidden("This invite is not owned by the authenticated user.")));
	}

	let revoked = services.invites.revoke_token(&token).await.is_some();
	Ok(Json(ArcanaInviteRevokeResponse { revoked }))
}

async fn invite_response(
	services: &crate::State,
	token: conduwuit_service::invites::ValidInviteToken,
) -> Result<ArcanaInviteResponse> {
	let room_name = match token.info.room_id.as_ref() {
		| Some(room_id) => services.rooms.state_accessor.get_name(room_id).await.ok(),
		| None => None,
	};
	let inviter_display_name = services.users.displayname(&token.info.inviter).await.ok();
	let inviter_avatar_url = services.users.avatar_url(&token.info.inviter).await.ok();

	let mut web_url = services
		.config
		.get_client_domain()
		.join(INVITE_WEB_PATH)
		.unwrap();
	web_url
		.path_segments_mut()
		.expect("invite URL should support path segments")
		.push(token.token.as_str());

	Ok(ArcanaInviteResponse {
		token: token.token,
		kind: Some("app".to_owned()),
		inviter: Some(ArcanaInviteIdentityResponse {
			user_id: Some(token.info.inviter.to_string()),
			display_name: inviter_display_name,
			avatar_url: inviter_avatar_url.map(|url| url.to_string()),
		}),
		target: None,
		room: token
			.info
			.room_id
			.as_ref()
			.map(|room_id| ArcanaInviteRoomResponse {
				room_id: Some(room_id.to_string()),
				room_name,
				is_dm: Some(true),
			}),
		web_url: Some(web_url.to_string()),
		expires_at: None,
		used: Some(token.info.used_at.is_some()),
	})
}

async fn user_from_access_token(services: &crate::State, token: &str) -> Result<OwnedUserId> {
	let Some((user_id, _device_id, status)) = services.users.find_from_token(token).await else {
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
	Ok(user_id)
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
	let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
	value.strip_prefix("Bearer ")
}
