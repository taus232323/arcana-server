use axum::{Extension, Router, extract::State, response::Redirect, routing::on};
use conduwuit_core::warn;
use conduwuit_service::{
	mailer::messages, threepid::session::ValidationSessions, users::HashedPassword,
};
use lettre::{Address, message::Mailbox};
use ruma::{ClientSecret, OwnedClientSecret, OwnedSessionId, UserId};
use serde::{Deserialize, Serialize};
use tower_sessions::Session;
use validator::{Validate, ValidationError, ValidationErrors};

use crate::{
	ROUTE_PREFIX, WebError,
	extract::PostForm,
	form,
	pages::{
		GET_POST, Result, TemplateContext,
		components::{UserCard, form::Form},
	},
	response,
	session::require_active,
	template,
};

const PENDING_PASSWORD_RESET_KEY: &str = "pending_password_reset";

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.route("/", on(GET_POST, route_reset_password))
		.route("/validate", on(GET_POST, route_reset_password_validate))
}

template! {
	struct ResetPassword use "reset_password.html.j2" {
		body: ResetPasswordBody
	}
}

#[derive(Debug)]
enum ResetPasswordBody {
	Form(Form<'static>),
	Unavailable,
}

form! {
	struct ResetPasswordRequestForm {
		email: Address where {
			input_type: "email",
			label: "Email address"
		}

		submit: "Send email"
	}
}

#[derive(Deserialize, Serialize)]
struct PendingPasswordReset {
	client_secret: OwnedClientSecret,
	session_id: OwnedSessionId,
}

async fn route_reset_password(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	session_store: Session,
	PostForm(form): PostForm<ResetPasswordRequestForm>,
) -> Result {
	if services.mailer.mailer().is_none() {
		return response!(ResetPassword::new(context, ResetPasswordBody::Unavailable));
	}

	if services.oidc.enabled() {
		return Err(WebError::BadRequest(
			"Password resets are not available on this server".to_owned(),
		));
	}

	let Some(form) = form else {
		return response!(ResetPassword::new(
			context.clone(),
			ResetPasswordBody::Form(ResetPasswordRequestForm::build(context))
		));
	};

	let client_secret = ClientSecret::new();
	let session_id = async {
		let Some(localpart) = services.threepid.get_localpart_for_email(&form.email).await else {
			warn!("No user is associated with the email address {}", form.email);
			return None;
		};

		let user_id =
			UserId::parse_with_server_name(localpart, services.globals.server_name()).unwrap();
		let display_name = services.users.displayname(&user_id).await.ok();

		match services
			.threepid
			.send_validation_code_email(
				Mailbox::new(display_name, form.email.clone()),
				|verification_code| messages::PasswordReset { verification_code },
				&client_secret,
				0,
			)
			.await
		{
			| Ok(session_id) => Some(session_id),
			| Err(err) => {
				warn!("Failed to send reset email to {}: {err}", form.email);
				None
			},
		}
	}
	.await
	.unwrap_or_else(ValidationSessions::generate_session_id);

	session_store
		.insert(PENDING_PASSWORD_RESET_KEY, PendingPasswordReset {
			client_secret: client_secret.into(),
			session_id,
		})
		.await
		.expect("should be able to serialize pending password reset");

	response!(Redirect::to(&format!(
		"{ROUTE_PREFIX}/account/password/reset/validate"
	)))
}

template! {
	struct ResetPasswordValidate use "reset_password_validate.html.j2" {
		body: ResetPasswordValidateBody
	}
}

#[derive(Debug)]
enum ResetPasswordValidateBody {
	ValidationPending {
		form: Form<'static>,
	},
	ResetSuccess {
		user_card: UserCard,
	},
}

form! {
	struct ResetPasswordForm {
		token: String where {
			input_type: "text",
			label: "Email code"
		},

		#[validate(length(min = 1, message = "Password cannot be empty"))]
		new_password: String where {
			input_type: "password",
			label: "New password",
			autocomplete: "new-password"
		},

		#[validate(must_match(other = "new_password", message = "Passwords must match"))]
		confirm_new_password: String where {
			input_type: "password",
			label: "Confirm new password",
			autocomplete: "new-password"
		}

		submit: "Reset password"
	}
}

async fn route_reset_password_validate(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	session_store: Session,
	PostForm(form): PostForm<ResetPasswordForm>,
) -> Result {
	let Some(pending) = session_store
		.get::<PendingPasswordReset>(PENDING_PASSWORD_RESET_KEY)
		.await
		.expect("should be able to deserialize pending password reset")
	else {
		return response!(WebError::BadRequest("No pending password reset.".to_owned()));
	};

	let Some(form) = form else {
		return response!(ResetPasswordValidate::new(
			context.clone(),
			ResetPasswordValidateBody::ValidationPending {
				form: ResetPasswordForm::build(context),
			},
		));
	};

	if let Err(errors) = form.validate() {
		return response!(ResetPasswordValidate::new(
			context.clone(),
			ResetPasswordValidateBody::ValidationPending {
				form: ResetPasswordForm::with_errors(context, errors),
			},
		));
	}

	let password_hash = match HashedPassword::new(&form.new_password) {
		| Ok(hash) => hash,
		| Err(err) => {
			let mut errors = ValidationErrors::new();
			errors.add(
				"new_password",
				ValidationError::new("malformed").with_message(err.message().into()),
			);
			return response!(ResetPasswordValidate::new(
				context.clone(),
				ResetPasswordValidateBody::ValidationPending {
					form: ResetPasswordForm::with_errors(context, errors),
				},
			));
		},
	};

	if let Err(message) = services
		.threepid
		.try_validate_session(&pending.session_id, &form.token)
		.await
	{
		let mut errors = ValidationErrors::new();
		errors.add(
			"token",
			ValidationError::new("invalid").with_message(message.to_string().into()),
		);
		return response!(ResetPasswordValidate::new(
			context.clone(),
			ResetPasswordValidateBody::ValidationPending {
				form: ResetPasswordForm::with_errors(context, errors),
			},
		));
	}

	let session = match services
		.threepid
		.get_valid_session(&pending.session_id, &pending.client_secret)
	{
		| Ok(session) => session,
		| Err(message) => {
			let mut errors = ValidationErrors::new();
			errors.add(
				"token",
				ValidationError::new("invalid").with_message(message.to_string().into()),
			);
			return response!(ResetPasswordValidate::new(
				context.clone(),
				ResetPasswordValidateBody::ValidationPending {
					form: ResetPasswordForm::with_errors(context, errors),
				},
			));
		},
	};

	let Some(localpart) = services
		.threepid
		.get_localpart_for_email(&session.email)
		.await
	else {
		return Err(WebError::BadRequest("Inapplicable threepid session.".to_owned()));
	};
	let user_id =
		UserId::parse_with_server_name(localpart, services.globals.server_name()).unwrap();

	if let Err(response) = require_active(&services, &user_id, true).await {
		return Ok(response);
	}

	let user_card = UserCard::for_local_user(&services, user_id.clone()).await;
	let _ = session.consume();
	services.users.set_password(&user_id, password_hash).await?;
	session_store
		.remove::<PendingPasswordReset>(PENDING_PASSWORD_RESET_KEY)
		.await
		.expect("should be able to remove pending password reset");

	response!(ResetPasswordValidate::new(context, ResetPasswordValidateBody::ResetSuccess {
		user_card
	},))
}
