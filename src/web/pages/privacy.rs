use axum::{Extension, Router, response::IntoResponse, routing::get};

use crate::{WebError, pages::TemplateContext, template};

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.route("/privacy", get(privacy))
		.route("/privacy/", get(privacy))
		.route("/terms", get(terms))
		.route("/terms/", get(terms))
		.route("/child-safety", get(child_safety))
		.route("/child-safety/", get(child_safety))
}

async fn privacy(Extension(mut context): Extension<TemplateContext>) -> Result<impl IntoResponse, WebError> {
	context.allow_indexing = true;

	template! {
		struct Privacy use "privacy.html.j2" {}
	}

	Ok(Privacy::new(context))
}

async fn terms(Extension(mut context): Extension<TemplateContext>) -> Result<impl IntoResponse, WebError> {
	context.allow_indexing = true;

	template! {
		struct Terms use "terms.html.j2" {}
	}

	Ok(Terms::new(context))
}

async fn child_safety(
	Extension(mut context): Extension<TemplateContext>,
) -> Result<impl IntoResponse, WebError> {
	context.allow_indexing = true;

	template! {
		struct ChildSafety use "child_safety.html.j2" {}
	}

	Ok(ChildSafety::new(context))
}
