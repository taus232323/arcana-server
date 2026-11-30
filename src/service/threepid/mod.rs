use std::{borrow::Cow, collections::HashMap, sync::Arc};

use conduwuit::{
	Err, Error, Result, SyncMutex,
	config::OidcProfileKeyImportMode,
	info,
	result::FlatOk,
	utils::{ReadyExt, stream::TryIgnore},
};
use database::{Deserialized, Map};
use futures::StreamExt;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use lettre::{Address, message::Mailbox};
use nonzero_ext::nonzero;
use ruma::{
	ClientSecret, OwnedClientSecret, OwnedSessionId, SessionId,
	api::error::{ErrorKind, LimitExceededErrorData},
};

pub mod session;

use crate::{
	Args, Dep, config,
	mailer::{self, messages::MessageTemplate},
	threepid::session::{ValidationSessions, ValidationState, ValidationToken},
};

pub struct Service {
	db: Data,
	services: Services,
	sessions: SyncMutex<ValidationSessions>,
	send_attempts: SyncMutex<HashMap<(OwnedClientSecret, Address), usize>>,
	ratelimiter: DefaultKeyedRateLimiter<Address>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailRequirement {
	/// Users may change their email, but cannot remove it entirely.
	Required,
	/// Users may change or remove their email.
	Optional,
	/// Users may see their email, but may not change it.
	Locked,
	/// Email features are disabled.
	Unavailable,
}

impl EmailRequirement {
	#[must_use]
	pub fn may_change(&self) -> bool { matches!(self, Self::Required | Self::Optional) }

	#[must_use]
	pub fn may_remove(&self) -> bool { matches!(self, Self::Optional) }

	#[must_use]
	pub fn may_view(&self) -> bool { !matches!(self, Self::Unavailable) }
}

struct Data {
	localpart_email: Arc<Map>,
	email_localpart: Arc<Map>,
}

struct Services {
	config: Dep<config::Service>,
	mailer: Dep<mailer::Service>,
}

struct ValidationChallenge {
	session_id: OwnedSessionId,
	token: Option<String>,
}

impl crate::Service for Service {
	fn build(args: Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				email_localpart: args.db["email_localpart"].clone(),
				localpart_email: args.db["localpart_email"].clone(),
			},
			services: Services {
				config: args.depend("config"),
				mailer: args.depend("mailer"),
			},
			sessions: SyncMutex::default(),
			send_attempts: SyncMutex::default(),
			ratelimiter: RateLimiter::keyed(Self::EMAIL_RATELIMIT),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	// Each address gets two tickets to send an email, which refill at a rate of
	// one per ten minutes. This allows two emails to be sent at once without
	// waiting (in case the first one gets eaten), but requires a wait of at
	// least ten minutes before sending another.
	const EMAIL_RATELIMIT: Quota =
		Quota::per_minute(nonzero!(10_u32)).allow_burst(nonzero!(2_u32));
	const VALIDATION_URL_PATH: &str = "/_continuwuity/3pid/email/validate";

	/// Check if users are required to have an email address.
	pub fn email_requirement(&self) -> EmailRequirement {
		if let Some(smtp) = &self.services.config.smtp {
			if let Some(oidc) = &self.services.config.oauth.oidc
				&& matches!(oidc.profile_key_import_mode, OidcProfileKeyImportMode::OnLogin)
				&& oidc.email_claim.is_some()
			{
				EmailRequirement::Locked
			} else if smtp.require_email_for_registration
				|| smtp.require_email_for_token_registration
			{
				EmailRequirement::Required
			} else {
				EmailRequirement::Optional
			}
		} else {
			EmailRequirement::Unavailable
		}
	}

	/// Send a validation message to an email address.
	///
	/// Returns the validation session ID on success.
	#[allow(clippy::impl_trait_in_params)]
	pub async fn send_validation_email<Template: MessageTemplate>(
		&self,
		recipient: Mailbox,
		prepare_body: impl FnOnce(String) -> Template,
		client_secret: &ClientSecret,
		send_attempt: usize,
	) -> Result<OwnedSessionId> {
		let challenge = self
			.issue_validation_session(recipient.email.clone(), client_secret, send_attempt, None)
			.await?;

		let Some(token) = challenge.token else {
			return Ok(challenge.session_id);
		};

		let mailer = self.services.mailer.expect_mailer()?;
		let mut validation_url = self
			.services
			.config
			.get_client_domain()
			.join(Self::VALIDATION_URL_PATH)
			.unwrap();

		validation_url
			.query_pairs_mut()
			.append_pair("session", challenge.session_id.as_str())
			.append_pair("token", &token);

		let message = prepare_body(validation_url.to_string());
		mailer.send(recipient, message).await?;

		Ok(challenge.session_id)
	}

	/// Send a validation message containing the code instead of a link.
	#[allow(clippy::impl_trait_in_params)]
	pub async fn send_validation_code_email<Template: MessageTemplate>(
		&self,
		recipient: Mailbox,
		prepare_body: impl FnOnce(String) -> Template,
		client_secret: &ClientSecret,
		send_attempt: usize,
	) -> Result<OwnedSessionId> {
		let play_review_code = self.play_review_code_for(&recipient.email);
		let challenge = self
			.issue_validation_session(
				recipient.email.clone(),
				client_secret,
				send_attempt,
				play_review_code.clone(),
			)
			.await?;

		let Some(token) = challenge.token else {
			return Ok(challenge.session_id);
		};

		if play_review_code.is_some() {
			// Review accounts: keep the normal client OTP UI, but never send
			// mail.
			info!("Play review login: skipped email for {} (fixed OTP)", recipient.email);
			return Ok(challenge.session_id);
		}

		let mailer = self.services.mailer.expect_mailer()?;
		let message = prepare_body(token);
		mailer.send(recipient, message).await?;

		Ok(challenge.session_id)
	}

	fn play_review_code_for(&self, email: &Address) -> Option<String> {
		let play_review = self.services.config.play_review.as_ref()?;
		let email = <Address as AsRef<str>>::as_ref(email);
		let matched = play_review
			.emails
			.iter()
			.any(|configured| configured.eq_ignore_ascii_case(email));
		matched.then(|| play_review.code.clone())
	}

	async fn issue_validation_session(
		&self,
		email: Address,
		client_secret: &ClientSecret,
		send_attempt: usize,
		fixed_token: Option<String>,
	) -> Result<ValidationChallenge> {
		let mut sessions = self.sessions.lock();
		let make_token = || match &fixed_token {
			| Some(code) => ValidationToken::new_fixed(code.clone()),
			| None => ValidationToken::new_random(),
		};

		let challenge = match sessions.get_session_by_client_secret(client_secret) {
			| Some(session) => {
				if session.email != email {
					return Err!(Request(InvalidParam("Wrong email for session.")));
				}

				match session.validation_state {
					| ValidationState::Validated => {
						return Ok(ValidationChallenge {
							session_id: session.session_id.clone(),
							token: None,
						});
					},
					| ValidationState::Pending(ref mut token) => {
						// Review accounts skip SMTP, so do not apply the email
						// send ratelimit.
						if fixed_token.is_none() && self.ratelimiter.check_key(&email).is_err() {
							return Err(Error::BadRequest(
								ErrorKind::LimitExceeded(LimitExceededErrorData::new()),
								"You're sending emails too fast, try again in a few minutes.",
							));
						}

						let mut send_attempts = self.send_attempts.lock();
						let last_send_attempt = send_attempts
							.entry((session.client_secret.clone(), session.email.clone()))
							.or_default();

						if send_attempt <= *last_send_attempt {
							return Ok(ValidationChallenge {
								session_id: session.session_id.clone(),
								token: None,
							});
						}

						*last_send_attempt = send_attempt;
						drop(send_attempts);

						*token = make_token();

						ValidationChallenge {
							session_id: session.session_id.clone(),
							token: Some(token.token.clone()),
						}
					},
				}
			},
			| None => {
				let session = sessions.create_session_with_token(
					email,
					client_secret.to_owned(),
					make_token(),
				);
				let ValidationState::Pending(token) = &session.validation_state else {
					unreachable!("session should be pending")
				};

				ValidationChallenge {
					session_id: session.session_id.clone(),
					token: Some(token.token.clone()),
				}
			},
		};

		Ok(challenge)
	}

	/// Attempt to mark a validation session as valid using a validation token.
	pub async fn try_validate_session(
		&self,
		session_id: &SessionId,
		supplied_token: &str,
	) -> Result<(), Cow<'static, str>> {
		let mut sessions = self.sessions.lock();

		let Some(session) = sessions.get_session(session_id) else {
			return Err("Validation session does not exist".into());
		};

		session.validation_state = match &session.validation_state {
			| ValidationState::Validated => {
				// If the session is already validated, do nothing.

				return Ok(());
			},
			| ValidationState::Pending(token) => {
				// Otherwise check the token and mark the session as valid.

				if *token != *supplied_token || !token.is_valid() {
					return Err("Validation token is invalid or expired, please request a new \
					            one"
					.into());
				}

				ValidationState::Validated
			},
		};

		Ok(())
	}

	/// Consume a validated validation session and return its email address.
	///
	/// Arcana registration, login, and password reset use this after the
	/// client submits the code from the email.
	pub async fn consume_valid_session(
		&self,
		session_id: &SessionId,
		client_secret: &ClientSecret,
	) -> Result<Address, Cow<'static, str>> {
		let mut sessions = self.sessions.lock();

		let Some(session) = sessions.get_session(session_id) else {
			return Err("Validation session does not exist".into());
		};

		if session.client_secret == client_secret
			&& matches!(session.validation_state, ValidationState::Validated)
		{
			let session = sessions.remove_session(session_id);
			Ok(session.email)
		} else {
			Err("This email address has not been validated. Did you use the code that was sent \
			     to you?"
				.into())
		}
	}

	/// Get a validated validation session.
	pub fn get_valid_session(
		&self,
		session_id: &SessionId,
		client_secret: &ClientSecret,
	) -> Result<ValidSession<'_>, Cow<'static, str>> {
		let mut sessions = self.sessions.lock();

		let Some(session) = sessions.get_session(session_id) else {
			return Err("Validation session does not exist".into());
		};

		if session.client_secret == client_secret
			&& matches!(session.validation_state, ValidationState::Validated)
		{
			let email = session.email.clone();

			Ok(ValidSession {
				email,
				session_id: session_id.to_owned(),
				service: self,
			})
		} else {
			Err("This email address has not been validated. Did you use the link that was sent \
			     to you?"
				.into())
		}
	}

	/// Associate a localpart with an email address.
	pub async fn associate_localpart_email(
		&self,
		localpart: &str,
		email: &Address,
	) -> Result<()> {
		let normalized_email = normalize_email(email.as_ref());

		match self.get_localpart_for_email(&normalized_email).await {
			| Some(existing_localpart) if existing_localpart != localpart => {
				// Another account is already using the supplied email.

				Err!(Request(ThreepidInUse("This email address is already in use.")))
			},
			| Some(_) => {
				// The supplied localpart is already associated with the
				// supplied email, no changes are necessary.
				Ok(())
			},
			| None => {
				let matching_localparts = self
					.find_localparts_for_normalized_email(&normalized_email)
					.await;

				if matching_localparts
					.iter()
					.any(|existing_localpart| existing_localpart != localpart)
				{
					return Err!(Request(ThreepidInUse("This email address is already in use.")));
				}

				// The supplied email is not already in use.

				// Remove the user's existing email first.
				let _ = self.disassociate_localpart_email(localpart).await;

				self.db.localpart_email.insert(localpart, &normalized_email);
				self.db.email_localpart.insert(&normalized_email, localpart);
				Ok(())
			},
		}
	}

	/// Given a localpart, remove its corresponding email address.
	///
	/// [`Self::get_localpart_for_email`] may be used if only the email is
	/// known.
	pub async fn disassociate_localpart_email(&self, localpart: &str) -> Option<Address> {
		let email = self.get_email_for_localpart(localpart).await?;

		self.db.localpart_email.remove(localpart);
		self.db
			.email_localpart
			.remove(&normalize_email(<Address as AsRef<str>>::as_ref(&email)));

		Some(email)
	}

	/// Get the email associated with a localpart, if one exists.
	pub async fn get_email_for_localpart(&self, localpart: &str) -> Option<Address> {
		self.db
			.localpart_email
			.get(localpart)
			.await
			.deserialized::<String>()
			.ok()
			.map(TryInto::try_into)
			.flat_ok()
	}

	/// Get the localpart associated with an email, if one exists.
	pub async fn get_localpart_for_email(
		&self,
		email: &(impl AsRef<str> + ?Sized),
	) -> Option<String> {
		let normalized_email = normalize_email(email.as_ref());

		if let Ok(localpart) = self
			.db
			.email_localpart
			.get(normalized_email.as_str())
			.await
			.deserialized()
		{
			return Some(localpart);
		}

		let mut matching_localparts = self
			.find_localparts_for_normalized_email(&normalized_email)
			.await;

		if matching_localparts.len() != 1 {
			return None;
		}

		let matching_localpart = matching_localparts.pop()?;

		self.db
			.email_localpart
			.insert(&normalized_email, &matching_localpart);

		Some(matching_localpart)
	}

	async fn find_localparts_for_normalized_email(&self, normalized_email: &str) -> Vec<String> {
		self.db
			.localpart_email
			.stream::<'_, String, String>()
			.ignore_err()
			.ready_filter(|(_, stored_email)| normalize_email(stored_email) == normalized_email)
			.take(2)
			.map(|(localpart, _)| localpart)
			.collect::<Vec<_>>()
			.await
	}
}

pub(crate) fn normalize_email(email: &str) -> String { email.trim().to_lowercase() }

#[cfg(test)]
mod tests {
	use super::normalize_email;

	#[test]
	fn normalize_email_trims_and_lowercases() {
		assert_eq!(normalize_email("  Alice@Example.COM "), "alice@example.com");
	}
}

pub struct ValidSession<'a> {
	pub email: Address,
	session_id: OwnedSessionId,
	service: &'a Service,
}

impl ValidSession<'_> {
	/// Consume this session, removing it from the database and releasing the
	/// lock it holds.
	#[must_use]
	pub fn consume(self) -> Address {
		self.service
			.sessions
			.lock()
			.remove_session(&self.session_id);

		self.email
	}
}
