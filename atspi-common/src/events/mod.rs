pub mod cache;
pub mod document;
pub mod event_body;
#[cfg(feature = "wrappers")]
pub mod event_wrappers;
pub mod focus;
pub mod keyboard;
pub mod mouse;
pub mod object;
pub mod registry;
pub mod terminal;
pub mod traits;
pub mod window;
pub use event_body::{
	EventBody, EventBodyBorrowed, EventBodyOwned, EventBodyQtBorrowed, EventBodyQtOwned,
};
#[cfg(feature = "wrappers")]
pub use event_wrappers::{
	CacheEvents, DocumentEvents, Event, EventListenerEvents, FocusEvents, KeyboardEvents,
	MouseEvents, ObjectEvents, TerminalEvents, WindowEvents,
};
pub use traits::{
	DBusInterface, DBusMatchRule, DBusMember, DBusProperties, EventProperties, EventTypeProperties,
	RegistryEventString,
};
#[cfg(feature = "zbus")]
pub use traits::{MessageConversion, MessageConversionExt};

/// AT-SPI senders use both a list of fields and a single structure containing
/// those fields. Compare the field signatures for both forms.
#[cfg(feature = "zbus")]
fn event_body_signature(signature: &zvariant::Signature) -> &zvariant::Signature {
	if let zvariant::Signature::Structure(fields) = signature {
		let mut args = fields.iter();
		if let (Some(inner @ zvariant::Signature::Structure(_)), None) = (args.next(), args.next())
		{
			return inner;
		}
	}
	signature
}
