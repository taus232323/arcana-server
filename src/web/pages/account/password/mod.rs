use axum::Router;

mod change;
mod reset;

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.nest("/change", change::build())
		.nest("/reset/", reset::build())
}
