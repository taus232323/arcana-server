use std::time::SystemTime;

use axum::{
	Extension, Router,
	extract::{Query, RawQuery, State},
	response::{IntoResponse, Redirect},
	routing::{get, on},
};
use conduwuit_api::client::handle_login;
use conduwuit_service::mailer::messages;
use lettre::message::Mailbox;
use openidconnect::core::CoreAuthPrompt;
use ruma::{ClientSecret, OwnedClientSecret, OwnedSessionId, OwnedUserId};
use serde::{Deserialize, Serialize};
use tower_sessions::Session;
use url::Url;

use crate::{
	ROUTE_PREFIX, WebError,
	extract::{Expect, PostForm},
	pages::{
		GET_POST, Result, TemplateContext,
		components::UserCard,
		oidc::{OIDC_SESSION_ID_KEY, OidcSession, OidcSessionState},
	},
	response,
	session::{LoginIntent, LoginQuery, LoginTarget, User, UserSession},
	template,
};

const PENDING_LOGIN_KEY: &str = "pending_login";

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.route("/login", on(GET_POST, route_login))
		.route("/login/validate", on(GET_POST, route_login_validate))
		.route("/logout", get(get_logout))
}

template! {
	struct Login use "login.html.j2" {
		body: LoginBody,
		login_type: LoginType,
		login_error: Option<String>
	}
}

#[derive(Debug)]
enum LoginBody {
	Unauthenticated {
		server_name: String,
		next: Option<LoginTarget>,
	},
	EmailCodePending {
		email: String,
		validation_error: bool,
	},
	Authenticated {
		user_card: UserCard,
	},
}

#[derive(Debug)]
enum LoginType {
	Interactive {
		registration_available: bool,
	},
	Oidc {
		redirect_url: Url,
		provider_name: Option<String>,
		provider_icon: Option<Url>,
	},
}

#[derive(Deserialize)]
struct LoginForm {
	identifier: Option<String>,
	password: String,
}

#[derive(Deserialize)]
struct LoginCodeForm {
	token: String,
}

#[derive(Deserialize, Serialize)]
struct PendingLogin {
	user_id: OwnedUserId,
	email: String,
	client_secret: OwnedClientSecret,
	session_id: OwnedSessionId,
	next: Option<LoginTarget>,
}

async fn route_login(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	Expect(Query(LoginQuery { next, reauthenticate, intent })): Expect<Query<LoginQuery>>,
	session_store: Session,
	user: User<true>,
	PostForm(form): PostForm<LoginForm>,
) -> Result {
	let user_id = user.into_session().map(|session| session.user_id);

	let login_type = if services.oidc.enabled() {
		let (session, redirect_url) = services
			.oidc
			.begin_session(match intent {
				| Some(LoginIntent::SwitchAccounts) => Some(CoreAuthPrompt::SelectAccount),
				| _ if reauthenticate => Some(CoreAuthPrompt::Consent),
				| _ => None,
			})
			.await;

		session_store
			.insert(OIDC_SESSION_ID_KEY, OidcSession {
				next: next.clone().unwrap_or_default(),
				state: OidcSessionState::CodeExchange { expected_user: user_id.clone(), session },
			})
			.await
			.expect("should be able to serialize OIDC session");

		LoginType::Oidc {
			redirect_url,
			provider_name: services.oidc.provider_name(),
			provider_icon: services.oidc.provider_icon(),
		}
	} else {
		LoginType::Interactive {
			registration_available: services
				.uiaa
				.registration_flow_status()
				.await
				.any_available(),
		}
	};

	let pending_login = if form.is_none() {
		session_store
			.get::<PendingLogin>(PENDING_LOGIN_KEY)
			.await
			.expect("should be able to deserialize pending login")
	} else {
		None
	};

	let body = if let Some(pending_login) = pending_login {
		LoginBody::EmailCodePending {
			email: pending_login.email,
			validation_error: false,
		}
	} else {
		match &user_id {
			| None => LoginBody::Unauthenticated {
				server_name: services.globals.server_name().to_string(),
				next: next.clone(),
			},
			| Some(user_id) => {
				if !reauthenticate {
					return response!(Redirect::to(&next.unwrap_or_default().target_path()));
				}

				let user_card = UserCard::for_local_user(&services, user_id.to_owned()).await;

				LoginBody::Authenticated { user_card }
			},
		}
	};

	let mut template = Login::new(context, body, login_type, None);

	if let Some(form) = form {
		let was_authenticated = user_id.is_some();
		let login_result = match (user_id, form.identifier) {
			| (Some(user_id), _) => services
				.users
				.check_password(&user_id, &form.password)
				.await
				.map(|()| user_id),
			| (None, Some(identifier)) =>
				handle_login(&services, &identifier, &form.password).await,
			| (None, None) => {
				return response!(WebError::BadRequest("No identity provided".to_owned()));
			},
		};

		let user_id = match login_result {
			| Ok(user_id) => user_id,
			| Err(err) => {
				let error_message = if let conduwuit_core::Error::Request(_, message, _) = err {
					message.into_owned()
				} else {
					"Internal login error".to_owned()
				};

				template.login_error = Some(error_message);
				return response!(template);
			},
		};

		if !was_authenticated {
			let pending = match begin_login(&services, user_id, next.clone()).await {
				| Ok(pending) => pending,
				| Err(err) => {
					template.login_error = Some(err.to_string());
					return response!(template);
				},
			};

			session_store
				.insert(PENDING_LOGIN_KEY, pending)
				.await
				.expect("should be able to serialize pending login");

			return response!(Redirect::to(&format!("{ROUTE_PREFIX}/account/login/validate")));
		}

		let user_session = UserSession { user_id, last_login: SystemTime::now() };

		session_store
			.insert(User::KEY, user_session)
			.await
			.expect("should be able to serialize user session");

		return response!(Redirect::to(&next.unwrap_or_default().target_path()));
	}

	response!(template)
}

async fn begin_login(
	services: &crate::State,
	user_id: OwnedUserId,
	next: Option<LoginTarget>,
) -> Result<PendingLogin> {
	let email = services
		.threepid
		.get_email_for_localpart(user_id.localpart())
		.await
		.ok_or_else(|| {
			WebError::BadRequest("This account does not have an email address.".to_owned())
		})?;
	let client_secret = ClientSecret::new();
	let session_id = services
		.threepid
		.send_validation_code_email(
			Mailbox::new(None, email.clone()),
			|verification_code| messages::LoginCode { user_id: &user_id, verification_code },
			&client_secret,
			0,
		)
		.await?;

	Ok(PendingLogin {
		user_id,
		email: <lettre::Address as AsRef<str>>::as_ref(&email).to_owned(),
		client_secret: client_secret.into(),
		session_id,
		next,
	})
}

async fn route_login_validate(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	session_store: Session,
	PostForm(form): PostForm<LoginCodeForm>,
) -> Result {
	let Some(pending) = session_store
		.get::<PendingLogin>(PENDING_LOGIN_KEY)
		.await
		.expect("should be able to deserialize pending login")
	else {
		return response!(WebError::BadRequest("No pending login.".to_owned()));
	};

	let mut validation_error = false;
	if let Some(form) = form {
		let validation = async {
			services
				.threepid
				.try_validate_session(&pending.session_id, &form.token)
				.await
				.map_err(|message| WebError::BadRequest(message.into_owned()))?;
			let email = services
				.threepid
				.consume_valid_session(&pending.session_id, &pending.client_secret)
				.await
				.map_err(|message| WebError::BadRequest(message.into_owned()))?;
			if <lettre::Address as AsRef<str>>::as_ref(&email) != pending.email.as_str() {
				return Err(WebError::BadRequest("Validation session mismatch.".to_owned()));
			}
			Ok::<_, WebError>(())
		}
		.await;

		if validation.is_err() {
			validation_error = true;
		} else {
			session_store
				.insert(User::KEY, UserSession {
					user_id: pending.user_id,
					last_login: SystemTime::now(),
				})
				.await
				.expect("should be able to serialize user session");
			session_store
				.remove::<PendingLogin>(PENDING_LOGIN_KEY)
				.await
				.expect("should be able to remove pending login");

			return response!(Redirect::to(&pending.next.unwrap_or_default().target_path()));
		}
	}

	response!(Login::new(
		context,
		LoginBody::EmailCodePending { email: pending.email, validation_error },
		LoginType::Interactive { registration_available: false },
		None,
	))
}

async fn get_logout(session: Session, RawQuery(query): RawQuery) -> impl IntoResponse {
	let _ = session.remove::<UserSession>(User::KEY).await;

	Redirect::to(&format!("{}/account/login?{}", ROUTE_PREFIX, query.unwrap_or_default()))
}
