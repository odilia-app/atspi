use super::Proxies;
use atspi_common::{AtspiError, InterfaceSet, ACCESSIBLE_ROOT_PATH};

#[tokio::test]
async fn interface_proxies_preserve_their_dbus_targets() {
	let conn = zbus::Connection::session().await.unwrap();
	let name = conn.unique_name().unwrap().as_str();
	let path = "/org/a11y/atspi/accessible/42";
	let proxy = zbus::Proxy::new(&conn, name, path, "org.a11y.atspi.Accessible")
		.await
		.unwrap();
	let available = Proxies { interfaces: InterfaceSet::all(), proxy: proxy.clone() };
	let missing = Proxies { interfaces: InterfaceSet::empty(), proxy };

	macro_rules! check {
		($method:ident, $interface:literal, $path:expr) => {{
			let typed = available.$method().await.unwrap();
			let target = typed.inner();
			assert_eq!(target.destination().as_str(), name);
			assert_eq!(target.path().as_str(), $path);
			assert_eq!(target.interface().as_str(), concat!("org.a11y.atspi.", $interface));
			assert!(matches!(
				missing.$method().await,
				Err(AtspiError::InterfaceNotAvailable($interface))
			));
		}};
	}

	check!(action, "Action", path);
	check!(application, "Application", ACCESSIBLE_ROOT_PATH);
	check!(cache, "Cache", "/org/a11y/atspi/cache");
	check!(collection, "Collection", path);
	check!(component, "Component", path);
	check!(document, "Document", path);
	check!(editable_text, "EditableText", path);
	check!(hyperlink, "Hyperlink", path);
	check!(hypertext, "Hypertext", path);
	check!(image, "Image", path);
	check!(selection, "Selection", path);
	check!(table, "Table", path);
	check!(table_cell, "TableCell", path);
	check!(text, "Text", path);
	check!(value, "Value", path);
}
