use atspi_common::events::cache::{AddAccessibleEvent, RemoveAccessibleEvent};
use atspi_common::events::CacheEvents;
use atspi_common::events::Event;
use atspi_common::{CacheItem, ObjectRef};
use atspi_connection::AccessibilityConnection;
use std::time::Duration;
use tokio_stream::StreamExt;
use zbus::Message;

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
			.build(&(add_body,)) // One D-Bus argument containing the entire cache item
			.unwrap()
	};

	assert_eq!(
		msg.body().signature(),
		&zbus::Signature::structure([zbus_lockstep::signal_body_type_signature!("AddAccessible")])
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

#[tokio::test]
async fn send_event_uses_the_connection_sender_and_preserves_the_payload() {
	let sender = AccessibilityConnection::new().await.unwrap();
	let receiver = AccessibilityConnection::new().await.unwrap();
	let name = sender.connection().unique_name().unwrap();
	let rule = format!(
		"type='signal',sender='{name}',interface='org.a11y.atspi.Cache',member='RemoveAccessible'"
	);
	let mut messages =
		zbus::MessageStream::for_match_rule(rule.as_str(), receiver.connection(), None)
			.await
			.unwrap();
	let item = ObjectRef::from_static_str_unchecked(":1.42", "/test/cache");
	let removed = ObjectRef::from_static_str_unchecked(":1.42", "/test/child");
	sender
		.send_event(RemoveAccessibleEvent {
			item: item.clone().into(),
			node_removed: removed.clone().into(),
		})
		.await
		.unwrap();

	let msg = tokio::time::timeout(Duration::from_secs(2), messages.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let header = msg.header();
	assert_eq!(header.sender().unwrap().as_str(), name.as_str());
	assert_eq!(header.path().unwrap(), item.path());
	assert_eq!(
		msg.body().signature(),
		&zbus_lockstep::signal_body_type_signature!("RemoveAccessible")
	);
	assert_eq!(msg.body().deserialize::<ObjectRef>().unwrap(), removed);
}
