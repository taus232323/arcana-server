use axum::Router;

mod grant;

pub(crate) fn build() -> Router<crate::State> {
	Router::new().nest("/grant/", grant::build())
}
