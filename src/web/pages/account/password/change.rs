use axum::{Extension, Router, extract::State, response::Redirect, routing::on};
use conduwuit_service::{mailer::messages, users::HashedPassword};
use lettre::message::Mailbox;
use ruma::{ClientSecret, OwnedClientSecret, OwnedSessionId, OwnedUserId, UserId};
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
	session::{LoginTarget, User},
	template,
};

const PENDING_PASSWORD_CHANGE_KEY: &str = "pending_password_change";

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.route("/", on(GET_POST, route_change_password))
		.route("/validate", on(GET_POST, route_change_password_validate))
}

template! {
	struct ChangePassword use "change_password.html.j2" {
		user_card: UserCard,
		body: ChangePasswordBody
	}
}

#[derive(Debug)]
enum ChangePasswordBody {
	Form(Form<'static>),
	CodePending {
		email: String,
		form: Form<'static>,
	},
	Success,
}

form! {
	struct ChangePasswordForm {
		#[validate(length(min = 1, message = "Current password cannot be empty"))]
		current_password: String where {
			input_type: "password",
			label: "Current password",
			autocomplete: "current-password"
		},

		#[validate(length(min = 1, message = "New password cannot be empty"))]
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

		submit: "Change password"
	}
}

form! {
	struct ChangePasswordCodeForm {
		token: String where {
			input_type: "text",
			label: "Email code"
		}

		submit: "Confirm password change"
	}
}

#[derive(Deserialize, Serialize)]
struct PendingPasswordChange {
	user_id: OwnedUserId,
	email: String,
	client_secret: OwnedClientSecret,
	session_id: OwnedSessionId,
	password_hash: HashedPassword,
}

async fn route_change_password(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	session_store: Session,
	user: User,
	PostForm(form): PostForm<ChangePasswordForm>,
) -> Result {
	if services.oidc.enabled() {
		return Err(WebError::BadRequest(
			"Password changing is not available on this server".to_owned(),
		));
	}

	let user_id = user.expect(LoginTarget::ChangePassword)?;
	let user_card = UserCard::for_local_user(&services, user_id.clone()).await;

	let body = if let Some(form) = form {
		match begin_password_change(&services, &user_id, form).await {
			| Ok(pending) => {
				session_store
					.insert(PENDING_PASSWORD_CHANGE_KEY, pending)
					.await
					.expect("should be able to serialize pending password change");
				return response!(Redirect::to(&format!(
					"{ROUTE_PREFIX}/account/password/change/validate"
				)));
			},
			| Err(errors) =>
				ChangePasswordBody::Form(ChangePasswordForm::with_errors(context.clone(), errors)),
		}
	} else {
		ChangePasswordBody::Form(ChangePasswordForm::build(context.clone()))
	};

	response!(ChangePassword::new(context, user_card, body))
}

async fn begin_password_change(
	services: &crate::State,
	user_id: &UserId,
	form: ChangePasswordForm,
) -> Result<PendingPasswordChange, ValidationErrors> {
	if let Err(errors) = form.validate() {
		return Err(errors);
	}

	if services
		.users
		.check_password(user_id, &form.current_password)
		.await
		.is_err()
	{
		let mut errors = ValidationErrors::new();
		errors.add(
			"current_password",
			ValidationError::new("wrong").with_message("Incorrect password".into()),
		);
		return Err(errors);
	}

	let password_hash = match HashedPassword::new(&form.new_password) {
		| Ok(hash) => hash,
		| Err(err) => {
			let mut errors = ValidationErrors::new();
			errors.add(
				"new_password",
				ValidationError::new("malformed").with_message(err.message().into()),
			);
			return Err(errors);
		},
	};

	let email = services
		.threepid
		.get_email_for_localpart(user_id.localpart())
		.await
		.ok_or_else(|| {
			let mut errors = ValidationErrors::new();
			errors.add(
				"current_password",
				ValidationError::new("missing_email")
					.with_message("This account does not have an email address.".into()),
			);
			errors
		})?;
	let client_secret = ClientSecret::new();
	let session_id = services
		.threepid
		.send_validation_code_email(
			Mailbox::new(None, email.clone()),
			|verification_code| messages::PasswordChange { verification_code },
			&client_secret,
			0,
		)
		.await
		.map_err(|err| {
			let mut errors = ValidationErrors::new();
			errors.add(
				"current_password",
				ValidationError::new("email_failed").with_message(err.message().into()),
			);
			errors
		})?;

	Ok(PendingPasswordChange {
		user_id: user_id.to_owned(),
		email: <lettre::Address as AsRef<str>>::as_ref(&email).to_owned(),
		client_secret: client_secret.into(),
		session_id,
		password_hash,
	})
}

async fn route_change_password_validate(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	session_store: Session,
	user: User,
	PostForm(form): PostForm<ChangePasswordCodeForm>,
) -> Result {
	let user_id = user.expect(LoginTarget::ChangePassword)?;
	let user_card = UserCard::for_local_user(&services, user_id.clone()).await;
	let Some(pending) = session_store
		.get::<PendingPasswordChange>(PENDING_PASSWORD_CHANGE_KEY)
		.await
		.expect("should be able to deserialize pending password change")
	else {
		return response!(WebError::BadRequest("No pending password change.".to_owned()));
	};

	if pending.user_id != user_id {
		return response!(WebError::BadRequest("Password change session mismatch.".to_owned()));
	}

	let Some(form) = form else {
		return response!(ChangePassword::new(
			context.clone(),
			user_card,
			ChangePasswordBody::CodePending {
				email: pending.email,
				form: ChangePasswordCodeForm::build(context),
			},
		));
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
		return response!(ChangePassword::new(
			context.clone(),
			user_card,
			ChangePasswordBody::CodePending {
				email: pending.email,
				form: ChangePasswordCodeForm::with_errors(context, errors),
			},
		));
	}

	let email = services
		.threepid
		.consume_valid_session(&pending.session_id, &pending.client_secret)
		.await
		.map_err(|message| WebError::BadRequest(message.into_owned()))?;
	if <lettre::Address as AsRef<str>>::as_ref(&email) != pending.email.as_str() {
		return response!(WebError::BadRequest("Validation session mismatch.".to_owned()));
	}

	services
		.users
		.set_password(&user_id, pending.password_hash)
		.await?;
	session_store
		.remove::<PendingPasswordChange>(PENDING_PASSWORD_CHANGE_KEY)
		.await
		.expect("should be able to remove pending password change");

	response!(ChangePassword::new(context, user_card, ChangePasswordBody::Success,))
}
