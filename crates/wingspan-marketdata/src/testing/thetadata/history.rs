use super::{FakeState, Params};
use crate::thetadata::Endpoint;
pub(super) fn respond(
    _state: &FakeState,
    _endpoint: Endpoint,
    _params: &Params,
) -> wiremock::ResponseTemplate {
    wiremock::ResponseTemplate::new(472).set_body_string("NO_DATA")
}
