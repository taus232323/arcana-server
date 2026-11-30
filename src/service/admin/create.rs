use conduwuit::{Err, Result, info, pdu::PartialPdu};
use futures::{FutureExt, StreamExt};
use ruma::{
	Int, OwnedRoomId, RoomId, UserId,
	events::{
		GlobalAccountDataEventType, StateEventContent, StateEventType, TimelineEventType,
		direct::DirectEvent,
		room::{
			canonical_alias::RoomCanonicalAliasEventContent,
			create::RoomCreateEventContent,
			guest_access::{GuestAccess, RoomGuestAccessEventContent},
			history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::{MembershipState, RoomMemberEventContent},
			name::RoomNameEventContent,
			power_levels::RoomPowerLevelsEventContent,
			topic::RoomTopicEventContent,
		},
	},
	room_version_rules::RoomIdFormatVersion,
};
use serde::Serialize;

use crate::Services;

// Upstream Ruma no longer provides this unstable state event.
#[derive(Serialize)]
struct RoomPreviewUrlsEventContent {
	disabled: bool,
}

impl StateEventContent for RoomPreviewUrlsEventContent {
	type StateKey = String;

	fn event_type(&self) -> StateEventType { StateEventType::from("m.room.url_previews") }
}

/// Create the admin room.
///
/// Users in this room are considered admins by conduwuit, and the room can be
/// used to issue admin commands by talking to the server user inside it.
pub async fn create_admin_room(services: &Services) -> Result {
	let room_version = services.config.default_room_version.clone();
	let room_version_rules = room_version
		.rules()
		.expect("default_room_version must be supported");
	let room_id = match room_version_rules.room_id_format {
		| RoomIdFormatVersion::V1 => {
			let room_id = RoomId::new_v1(services.globals.server_name());
			services
				.rooms
				.short
				.get_or_create_shortroomid(&room_id)
				.await;
			Some(room_id)
		},
		| RoomIdFormatVersion::V2 => None,
		| _ => panic!("Unknown room version format"),
	};

	let state_lock = services.rooms.state.mutex.lock("!new-room").await;

	// Create a user for the server
	let server_user = services.globals.server_user.as_ref();
	services.users.create_shadow_account(server_user).await?;

	let mut create_content = if room_version_rules.authorization.use_room_create_sender {
		RoomCreateEventContent::new_v1(server_user.into())
	} else {
		RoomCreateEventContent::new_v11()
	};

	create_content.federate = true;
	create_content.room_version = room_version.clone();

	info!(
		"Creating admin room {} with version {}",
		room_id
			.clone()
			.map_or_else(|| "<not known ahead of time>".to_owned(), |id| id.as_str().to_owned()),
		room_version
	);

	// 1. The room create event
	let create_event_id = services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &create_content),
			server_user,
			room_id.as_deref(),
			&state_lock,
		)
		.boxed()
		.await?;
	let room_id = room_id.unwrap_or_else(|| {
		RoomId::new_v2(
			create_event_id
				.as_str()
				.strip_prefix("$")
				.expect("event ID must start with a $ sigil"),
		)
		.expect("event ID without sigil must be a valid room ID")
	});

	// 2. Make server user/bot join
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(
				String::from(server_user),
				&RoomMemberEventContent::new(MembershipState::Join),
			),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	// 3. Power levels
	let mut power_levels_content =
		RoomPowerLevelsEventContent::new(&room_version_rules.authorization);
	if !room_version_rules
		.authorization
		.explicitly_privilege_room_creators
	{
		power_levels_content
			.users
			.insert(server_user.into(), Int::MAX);
	}
	// Prevent common foot-shotguns
	power_levels_content
		.events
		.insert(TimelineEventType::RoomTombstone, Int::MAX);
	power_levels_content
		.events
		.insert(TimelineEventType::RoomEncryption, Int::MAX);
	power_levels_content
		.events
		.insert(TimelineEventType::RoomCanonicalAlias, Int::MAX);
	power_levels_content.invite = power_levels_content.state_default;

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &power_levels_content),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	// 4.1 Join Rules
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &RoomJoinRulesEventContent::new(JoinRule::Invite)),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	// 4.2 History Visibility
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(
				String::new(),
				&RoomHistoryVisibilityEventContent::new(HistoryVisibility::Shared),
			),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	// 4.3 Guest Access
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(
				String::new(),
				&RoomGuestAccessEventContent::new(GuestAccess::Forbidden),
			),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	// 5. Events implied by name and topic
	let room_name = format!("{} Admin Room", services.config.server_name);
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &RoomNameEventContent::new(room_name)),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	let room_topic = format!("Manage {} | Run commands prefixed with `!admin` | Run `!admin -h` for help | Documentation: https://continuwuity.org/", services.config.server_name);
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &RoomTopicEventContent::markdown(room_topic)),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	// 6. Room alias
	let mut alias_content = RoomCanonicalAliasEventContent::new();
	alias_content.alias = Some(services.globals.admin_alias.clone());

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &alias_content),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	services
		.rooms
		.alias
		.set_alias(&services.globals.admin_alias, &room_id, server_user)?;

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &RoomPreviewUrlsEventContent { disabled: true }),
			server_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	Ok(())
}

pub async fn create_or_get_direct_room(
	services: &Services,
	sender_user: &UserId,
	recipient_user: &UserId,
) -> Result<OwnedRoomId> {
	if sender_user == recipient_user {
		return Err!("Cannot create a direct room with yourself");
	}

	if let Ok(direct_event) = services
		.account_data
		.get_global::<DirectEvent>(sender_user, GlobalAccountDataEventType::Direct)
		.await
	{
		if let Some(room_ids) = direct_event
			.content
			.0
			.iter()
			.find(|(user, _)| user.to_string() == recipient_user.as_str())
			.map(|(_, room_ids)| room_ids)
		{
			for room_id in room_ids {
				if services
					.rooms
					.state_cache
					.is_joined(sender_user, room_id)
					.await
					&& services
						.rooms
						.state_cache
						.room_joined_count(room_id)
						.await
						.unwrap_or(0)
						<= 2
				{
					info!(
						"Reusing direct room {} for {} and {}",
						room_id, sender_user, recipient_user
					);
					return Ok(room_id.to_owned());
				}
			}
		}
	}

	let shared_rooms = services
		.rooms
		.state_cache
		.get_shared_rooms(sender_user, recipient_user);
	futures::pin_mut!(shared_rooms);
	while let Some(room_id) = shared_rooms.next().await {
		if services
			.rooms
			.state_cache
			.room_joined_count(&room_id)
			.await
			.unwrap_or(0)
			<= 2
		{
			info!("Reusing shared room {} for {} and {}", room_id, sender_user, recipient_user);
			ensure_direct_account_data(services, sender_user, recipient_user, &room_id).await?;
			ensure_direct_account_data(services, recipient_user, sender_user, &room_id).await?;
			return Ok(room_id.to_owned());
		}
	}

	let room_version = services.server.config.default_room_version.clone();
	let room_version_rules = room_version
		.rules()
		.expect("default room version must be supported");
	let preset_room_id = match room_version_rules.room_id_format {
		| RoomIdFormatVersion::V1 => {
			let room_id = RoomId::new_v1(services.globals.server_name());
			services
				.rooms
				.short
				.get_or_create_shortroomid(&room_id)
				.await;
			Some(room_id)
		},
		| RoomIdFormatVersion::V2 => None,
		| _ => panic!("Unknown room version format"),
	};
	let state_lock = services.rooms.state.mutex.lock("!new-direct-room").await;

	let mut create_content = if room_version_rules.authorization.use_room_create_sender {
		RoomCreateEventContent::new_v1(sender_user.to_owned())
	} else {
		RoomCreateEventContent::new_v11()
	};
	create_content.federate = true;
	create_content.room_version = room_version.clone();

	info!("Creating direct room with version {}", room_version);

	let create_event_id = services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &create_content),
			sender_user,
			preset_room_id.as_deref(),
			&state_lock,
		)
		.boxed()
		.await?;
	let room_id = preset_room_id.unwrap_or_else(|| {
		RoomId::new_v2(
			create_event_id
				.as_str()
				.strip_prefix("$")
				.expect("event ID must start with a $ sigil"),
		)
		.expect("event ID without sigil must be a valid room ID")
	});

	let mut sender_member = RoomMemberEventContent::new(MembershipState::Join);
	sender_member.displayname = services.users.displayname(sender_user).await.ok();
	sender_member.avatar_url = services.users.avatar_url(sender_user).await.ok();
	sender_member.is_direct = Some(true);

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::from(sender_user), &sender_member),
			sender_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	let mut power_levels_content =
		RoomPowerLevelsEventContent::new(&room_version_rules.authorization);
	power_levels_content
		.users
		.insert(sender_user.to_owned(), 100.into());

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &power_levels_content),
			sender_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(String::new(), &RoomJoinRulesEventContent::new(JoinRule::Invite)),
			sender_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(
				String::new(),
				&RoomHistoryVisibilityEventContent::new(HistoryVisibility::Shared),
			),
			sender_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(
				String::new(),
				&RoomGuestAccessEventContent::new(GuestAccess::Forbidden),
			),
			sender_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	drop(state_lock);

	let state_lock = services.rooms.state.mutex.lock(&room_id).await;
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(recipient_user.to_string(), &{
				let mut member = RoomMemberEventContent::new(MembershipState::Invite);
				member.displayname = services.users.displayname(recipient_user).await.ok();
				member.avatar_url = services.users.avatar_url(recipient_user).await.ok();
				member.is_direct = Some(true);
				member
			}),
			sender_user,
			Some(&room_id),
			&state_lock,
		)
		.boxed()
		.await?;

	ensure_direct_account_data(services, sender_user, recipient_user, &room_id).await?;
	ensure_direct_account_data(services, recipient_user, sender_user, &room_id).await?;

	info!("Created direct room {} for {} and {}", room_id, sender_user, recipient_user);

	Ok(room_id)
}

async fn ensure_direct_account_data(
	services: &Services,
	user_id: &UserId,
	peer_user: &UserId,
	room_id: &RoomId,
) -> Result<()> {
	let mut direct_rooms = services
		.account_data
		.get_global::<DirectEvent>(user_id, GlobalAccountDataEventType::Direct)
		.await
		.map(|event| event.content.0)
		.unwrap_or_default();

	let peer_user_key = peer_user.to_owned().into();
	let room_ids = direct_rooms.entry(peer_user_key).or_default();
	if !room_ids.iter().any(|existing| existing == room_id) {
		room_ids.push(room_id.to_owned());
	}

	let data = serde_json::json!({
		"type": "m.direct",
		"content": direct_rooms,
	});

	services
		.account_data
		.update(None, user_id, GlobalAccountDataEventType::Direct.to_string().into(), &data)
		.await
}
