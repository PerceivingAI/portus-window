mod authority;
mod broker;
pub(crate) mod consent;
mod domain;
mod webkit;

pub use domain::{
    validate_action, validate_domain, AuthDomainError, AuthSiteBundle, ValidatedAuthRequest,
    ValidatedAuthTarget,
};

pub use authority::{
    dispatch_action, AuthAuthorityError, AuthGrantTarget, AuthenticatedSessionAuthority,
    PendingAuthGrant,
};
pub(crate) use broker::BrokeredCookie;
pub use broker::{AuthBrokerError, AuthenticatedSessionBroker, BrokerSessionMetadata};
pub use webkit::{AppliedSessionMetadata, AuthWebKitError, AuthenticatedSessionWebKit};

pub use consent::{AuthConsentController, AuthConsentError, AuthConsentView};
