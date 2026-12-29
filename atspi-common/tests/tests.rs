use assert_matches::assert_matches;
use atspi_common::events::cache::{AddAccessibleEvent, RemoveAccessibleEvent};
use atspi_common::events::CacheEvents;
use atspi_common::events::Event;
use atspi_common::{AtspiError, CacheItem, ObjectRef};
use atspi_connection::AccessibilityConnection;
use std::time::Duration;
use tokio_stream::StreamExt;
use zbus::Message;

fn remove_accessible_signal() -> zbus::message::Builder<'static> {
	Message::signal("/org/a11y/atspi/cache", "org.a11y.atspi.Cache", "RemoveAccessible")
		.sender(":1.1")
}

#[test]
fn remove_accessible_accepts_fields_and_a_single_structure() {
	let removed = ObjectRef::from_static_str_unchecked(":1.42", "/test/child");
	let fields = remove_accessible_signal().build(&removed).unwrap();
	let structure = remove_accessible_signal().build(&(&removed,)).unwrap();

	for msg in [&fields, &structure] {
		let direct = RemoveAccessibleEvent::try_from(msg).unwrap();
		assert_eq!(direct.node_removed, removed);
		let cache = CacheEvents::try_from(msg).unwrap();
		assert_eq!(cache, CacheEvents::Remove(direct));
		assert_eq!(Event::try_from(msg).unwrap(), Event::Cache(cache));
	}
}

#[test]
fn remove_accessible_rejects_invalid_signatures() {
	let removed = ObjectRef::from_static_str_unchecked(":1.42", "/test/child");
	let extra_nesting = remove_accessible_signal().build(&((&removed,),)).unwrap();
	let extra_argument = remove_accessible_signal().build(&(&removed, 42_u32)).unwrap();

	for msg in [&extra_nesting, &extra_argument] {
		assert_matches!(RemoveAccessibleEvent::try_from(msg), Err(AtspiError::SignatureMatch(_)));
		assert_matches!(CacheEvents::try_from(msg), Err(AtspiError::SignatureMatch(_)));
		assert_matches!(Event::try_from(msg), Err(AtspiError::SignatureMatch(_)));
	}
}

#[tokio::test]
async fn test_recv_remove_accessible() {
	let atspi = atspi_connection::AccessibilityConnection::new().await.unwrap();
	atspi.register_event::<RemoveAccessibleEvent>().await.unwrap();
	let unique_bus_name = atspi.connection().unique_name().unwrap();

	let events = tokio_stream::StreamExt::timeout(atspi.event_stream(), Duration::from_secs(1));
	tokio::pin!(events);

	let msg = {
		let remove_body =
			ObjectRef::from_static_str_unchecked(":69.420", "/org/a11y/atspi/accessible/remove");

		let path = "/org/a11y/atspi/accessible/cache";
		let iface = "org.a11y.atspi.Cache";
		let member = "RemoveAccessible";

		zbus::Message::signal(path, iface, member)
			.sender(unique_bus_name.clone())
			.build(&remove_body)
			.unwrap()
	};

	// Retrieve the signature of the body of 'RemoveAccessible' signal from XML
	// and compare it to the signature of the body of the message
	assert_eq!(
		msg.body().signature(),
		&zbus_lockstep::signal_body_type_signature!("RemoveAccessible")
	);

	atspi.connection().send(&msg).await.unwrap();

	loop {
		let to = events.try_next().await;
		let bus_event = to.expect("stream timed out").expect("stream closed");

		let Ok(event) = bus_event else {
			// Likely a "org.freedesktop.DBus" event, which we ignore.
			continue;
		};

		if let Event::Cache(CacheEvents::Remove(event)) = event {
			// If we were not sender of the signal, continue listening.
			if event.item.name().unwrap().as_str() != unique_bus_name.as_str() {
				continue;
			}

			let (name, path) = (event.node_removed.name(), event.node_removed.path());
			assert_eq!(name.unwrap().as_str(), ":69.420");
			assert_eq!(path.as_str(), "/org/a11y/atspi/accessible/remove");

			// If we were sender, break the loop.
			break;
		}
	}
}

#[tokio::test]
async fn test_recv_add_accessible() {
	let atspi = AccessibilityConnection::new().await.unwrap();
	atspi.register_event::<AddAccessibleEvent>().await.unwrap();
	let unique_bus_name = atspi.connection().unique_name().unwrap();

	let events = tokio_stream::StreamExt::timeout(atspi.event_stream(), Duration::from_secs(1));
	tokio::pin!(events);

	let msg: zbus::Message = {
		let path = "/org/a11y/atspi/cache";
		let iface = "org.a11y.atspi.Cache";
		let member = "AddAccessible";

		let add_body = CacheItem::default();

		zbus::Message::signal(path, iface, member)
			.sender(unique_bus_name.clone())
			.build(&add_body)
			.unwrap()
	};

	assert_eq!(
		msg.body().signature(),
		&zbus_lockstep::signal_body_type_signature!("AddAccessible")
	);

	atspi
		.connection()
		.send(&msg)
		.await
		.expect("Message sending unsuccessful");

	loop {
		let to = events.try_next().await;
		let bus_event = to.expect("stream timed out").expect("stream closed");

		let Ok(event) = bus_event else {
			// Likely a "org.freedesktop.DBus" event, which we ignore.
			continue;
		};

		if let Event::Cache(CacheEvents::Add(AddAccessibleEvent { node_added, item })) = event {
			// If we did not send the signal, continue listening.
			if item.name().unwrap().as_str() != unique_bus_name.as_str() {
				continue;
			}
			assert_eq!(node_added.object.path_as_str(), "/org/a11y/atspi/accessible/object");
			assert_eq!(node_added.app.path_as_str(), "/org/a11y/atspi/accessible/application");
			assert_eq!(node_added.parent.path_as_str(), "/org/a11y/atspi/accessible/parent");

			// If we did, break the loop.
			break;
		}
	}
}

// It appears to be common practice to send the `Cache` signals with the
// body sent unmarshalled - with outer parentheses. This is a test to ensure
// that we can handle that case.
#[tokio::test]
async fn test_recv_add_accessible_unmarshalled_body() {
	let atspi = AccessibilityConnection::new().await.unwrap();
	atspi.register_event::<AddAccessibleEvent>().await.unwrap();
	let unique_bus_name = atspi.connection().unique_name().unwrap();

	let events = tokio_stream::StreamExt::timeout(atspi.event_stream(), Duration::from_secs(1));
	tokio::pin!(events);

	let msg: zbus::Message = {
		let path = "/org/a11y/atspi/null";
		let iface = "org.a11y.atspi.Cache";
		let member = "AddAccessible";

		let add_body = CacheItem::default();

		Message::signal(path, iface, member)
			.sender(unique_bus_name.clone())
			.build(&(add_body)) // <--- Note the unmarshalled body
			.unwrap()
	};

	assert_eq!(
		msg.body().signature(),
		&zbus_lockstep::signal_body_type_signature!("AddAccessible")
	);

	atspi
		.connection()
		.send(&msg)
		.await
		.expect("Message sending unsuccessful");

	loop {
		let to = events.try_next().await;
		let bus_event = to.expect("stream timed out").expect("stream closed");

		let Ok(event) = bus_event else {
			// Likely a "org.freedesktop.DBus" event, which we ignore.
			continue;
		};

		if let Event::Cache(CacheEvents::Add(AddAccessibleEvent { node_added, item })) = event {
			// If we did not send the signal, continue listening.
			if item.name().unwrap().as_str() != unique_bus_name.as_str() {
				continue;
			}

			assert_eq!(node_added.object.path_as_str(), "/org/a11y/atspi/accessible/object");
			assert_eq!(node_added.app.path_as_str(), "/org/a11y/atspi/accessible/application");
			assert_eq!(node_added.parent.path_as_str(), "/org/a11y/atspi/accessible/parent");

			// If we did, break the loop.
			break;
		}
	}
}
