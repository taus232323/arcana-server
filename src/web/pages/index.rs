use axum::{Extension, Router, extract::State, routing::get};

use crate::{
	pages::{Result, TemplateContext},
	response, template,
};

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.route("/", get(get_index))
		.route(&format!("{}/", crate::ROUTE_PREFIX), get(get_index))
		.route(&format!("{}/_book", crate::ROUTE_PREFIX), get(get_book))
}

template! {
	struct Index use "index.html.j2" {
		first_run: bool,
		android_store_download: Option<String>,
		android_fdroid_download: Option<String>,
		ios_download: Option<String>
	}
}

async fn get_index(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
) -> Result {
	response!(Index::new(
		context,
		services.firstrun.is_first_run(),
		services
			.config
			.well_known
			.android_store_download
			.clone()
			.map(|url| url.to_string()),
		services
			.config
			.well_known
			.android_fdroid_download
			.clone()
			.map(|url| url.to_string()),
		services
			.config
			.well_known
			.ios_download
			.clone()
			.map(|url| url.to_string()),
	))
}

template! {
	struct Book use "book.html.j2" {}
}

async fn get_book(Extension(context): Extension<TemplateContext>) -> Result {
	response!(Book::new(context))
}
