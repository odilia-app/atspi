//! Extends [`crate::AccessibilityConnection`] with lazy peer-to-peer (P2P) capabilities.
//!
//! # Considerations on using executors and P2P
//!
//! Every connection has a zbus `Executor` instance, on which tasks can be launched. Internally, zbus uses this executor for all sorts of tasks: listening for D-Bus signals,
//! keeping property caches up to date, handling timeout errors, etc.
//!
//! When zbus users use `tokio` (zbus feature "tokio" set), zbus will latch onto the tokio runtime.
//! The `Executor` instance will be empty and all zbus tasks are run on the user's tokio runtime.
//! However, when using any other executor (smol, glommio, etc.), each `Connection` will spin up a thread with an `async_executor::Executor`.
//!
//! Typically an application will have a single connection, but with P2P, your application will have a connection with each queried application that supports it.
//! Consequently, on anything but tokio, applications will get an extra thread with an `async_executor` for each connection!
//! (So picking smol won't necessarily make your application small in the context of P2P.)

use atspi_common::{object_ref::ObjectRefOwned, AtspiError, ACCESSIBLE_ROOT_PATH};
use atspi_proxies::{
	accessible::AccessibleProxy, application::ApplicationProxy, proxy_ext::ProxyExt,
};
use futures_lite::stream::StreamExt;
use std::{
	collections::HashMap,
	future::Future,
	sync::{Arc, Mutex},
	task::{Poll, Waker},
	time::{Duration, Instant},
};
use zbus::{
	conn::Builder,
	fdo::DBusProxy,
	names::{BusName, OwnedUniqueName, OwnedWellKnownName, UniqueName},
	proxy::CacheProperties,
	zvariant::ObjectPath,
	Address,
};

use crate::AtspiResult;

const DISCOVERY_DEADLINE: Duration = Duration::from_secs(1);

/// A direct P2P connection to one accessible application.
#[derive(Clone, Debug)]
pub struct Peer {
	unique_name: OwnedUniqueName,
	well_known_name: Option<OwnedWellKnownName>,
	socket_address: Address,
	p2p_connection: zbus::Connection,
}

impl Peer {
	fn for_alias(&self, alias: Option<OwnedWellKnownName>) -> Self {
		let mut peer = self.clone();
		peer.well_known_name = alias;
		peer
	}

	/// Returns the canonical unique bus name of the peer.
	#[must_use]
	pub fn unique_name(&self) -> &OwnedUniqueName {
		&self.unique_name
	}

	/// Returns the well-known bus name requested by this lookup, if any.
	///
	/// Peers are cached canonically by unique owner, so unique-name lookups and
	/// [`P2P::peers`] snapshots return `None`, while well-known lookups return
	/// the requested alias.
	#[must_use]
	pub fn well_known_name(&self) -> Option<&OwnedWellKnownName> {
		self.well_known_name.as_ref()
	}

	/// Returns the socket [`Address`] of the peer.
	#[must_use]
	pub fn socket_address(&self) -> &Address {
		&self.socket_address
	}

	/// Returns the p2p [`Connection`][zbus::Connection] of the peer.
	#[must_use = "The reference to the peer's zbus::Connection must be used"]
	pub fn connection(&self) -> &zbus::Connection {
		&self.p2p_connection
	}

	/// Try to create a new `Peer` from a bus name immediately.
	///
	/// Prefer [`P2P::get_peer`], which coalesces concurrent attempts and caches
	/// P2P unavailability.
	///
	/// # Errors
	/// Returns an error if name resolution, address retrieval, address parsing,
	/// or direct connection setup fails (including exceeding the discovery deadline).
	pub async fn try_from_bus_name(
		bus_name: BusName<'_>,
		conn: &zbus::Connection,
	) -> AtspiResult<Self> {
		let (owner, alias) = match bus_name {
			BusName::Unique(owner) => (OwnedUniqueName::from(owner.clone()), None),
			BusName::WellKnown(name) => {
				let owner = DBusProxy::new(conn)
					.await?
					.get_name_owner(BusName::WellKnown(name.clone()))
					.await?;
				(owner, Some(OwnedWellKnownName::from(name.clone())))
			}
		};

		match discover(conn.clone(), owner).await {
			DiscoveryResult::Ready(peer) => Ok(peer.for_alias(alias)),
			DiscoveryResult::Unsupported => Err(AtspiError::Owned(
				"application does not support peer-to-peer connections".into(),
			)),
			DiscoveryResult::MissingOwner(message) | DiscoveryResult::Transient(message) => {
				Err(AtspiError::Owned(message))
			}
		}
	}

	/// Returns a [`Proxies`][atspi_proxies::proxy_ext::Proxies] object for the given object path.
	/// A `Proxies` object is used to obtain any of the proxies the object supports.
	///
	/// # Errors
	/// Returns an error if the accessible proxy cannot be built or queried.
	pub async fn proxies(
		&'_ self,
		path: &ObjectPath<'_>,
	) -> AtspiResult<atspi_proxies::proxy_ext::Proxies<'_>> {
		let accessible_proxy = AccessibleProxy::builder(&self.p2p_connection)
			.path(path.to_owned())?
			.destination(&self.unique_name)?
			.cache_properties(CacheProperties::No)
			.build()
			.await?;

		accessible_proxy.proxies().await
	}

	/// Returns an [`AccessibleProxy`] for the root accessible object of the peer.
	///
	/// # Errors
	/// In case of an invalid connection.
	pub async fn as_root_accessible_proxy(&self) -> AtspiResult<AccessibleProxy<'_>> {
		AccessibleProxy::builder(&self.p2p_connection)
			.path(ACCESSIBLE_ROOT_PATH)?
			.destination(&self.unique_name)?
			.cache_properties(CacheProperties::No)
			.build()
			.await
			.map_err(AtspiError::from)
	}

	/// Returns an [`AccessibleProxy`] for the accessible object of the peer.
	///
	/// # Errors
	/// In case of an invalid connection or object path.
	pub async fn as_accessible_proxy(
		&self,
		obj: &ObjectRefOwned,
	) -> AtspiResult<AccessibleProxy<'_>> {
		AccessibleProxy::builder(&self.p2p_connection)
			.path(obj.path())?
			.destination(&self.unique_name)?
			.cache_properties(CacheProperties::No)
			.build()
			.await
			.map_err(AtspiError::from)
	}
}

#[derive(Debug, Default)]
struct FlightState {
	done: bool,
	wakers: Vec<Waker>,
}

/// One-shot async broadcast barrier for coalescing concurrent discovery attempts.
#[derive(Debug, Default)]
struct Flight {
	state: Mutex<FlightState>,
}

impl Flight {
	fn finish(&self) {
		let wakers = {
			let mut state = self.state.lock().expect("peer flight lock poisoned");
			if state.done {
				return;
			}
			state.done = true;
			std::mem::take(&mut state.wakers)
		};
		for waker in wakers {
			waker.wake();
		}
	}

	async fn wait(&self) {
		std::future::poll_fn(|cx| {
			let mut state = self.state.lock().expect("peer flight lock poisoned");
			if state.done {
				Poll::Ready(())
			} else {
				if !state.wakers.iter().any(|waker| waker.will_wake(cx.waker())) {
					state.wakers.push(cx.waker().clone());
				}
				Poll::Pending
			}
		})
		.await;
	}
}

#[derive(Debug)]
enum OwnerState {
	Discovering(Arc<Flight>),
	Ready(Peer),
	Unsupported,
	Transient { failures: u32, retry_at: Instant },
}

enum DiscoveryResult {
	Ready(Peer),
	Unsupported,
	MissingOwner(String),
	Transient(String),
}

struct DiscoveryCleanup {
	owners: Arc<Mutex<HashMap<OwnedUniqueName, OwnerState>>>,
	owner: OwnedUniqueName,
	flight: Arc<Flight>,
	armed: bool,
}

impl Drop for DiscoveryCleanup {
	fn drop(&mut self) {
		if !self.armed {
			return;
		}
		let removed = {
			let mut owners = self.owners.lock().expect("peer state lock poisoned");
			let matches = matches!(
				owners.get(&self.owner),
				Some(OwnerState::Discovering(current)) if Arc::ptr_eq(current, &self.flight)
			);
			if matches {
				owners.remove(&self.owner);
			}
			matches
		};
		if removed {
			self.flight.finish();
		}
	}
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Peers {
	owners: Arc<Mutex<HashMap<OwnedUniqueName, OwnerState>>>,
}

impl Peers {
	fn snapshot(&self) -> Vec<Peer> {
		let mut peers: Vec<_> = self
			.owners
			.lock()
			.expect("peer state lock poisoned")
			.values()
			.filter_map(|state| match state {
				OwnerState::Ready(peer) => Some(peer.clone()),
				_ => None,
			})
			.collect();
		peers.sort_by(|left, right| left.unique_name.cmp(&right.unique_name));
		peers
	}

	async fn get_for_owner(
		&self,
		connection: &zbus::Connection,
		owner: OwnedUniqueName,
	) -> Option<Peer> {
		let now = Instant::now();
		let flight = {
			let mut owners = self.owners.lock().expect("peer state lock poisoned");
			match owners.get(&owner) {
				Some(OwnerState::Ready(peer)) => return Some(peer.clone()),
				Some(OwnerState::Unsupported) => return None,
				Some(OwnerState::Transient { retry_at, .. }) if *retry_at > now => return None,
				Some(OwnerState::Discovering(flight)) => Arc::clone(flight),
				current => {
					let previous_failures = match current {
						Some(OwnerState::Transient { failures, .. }) => *failures,
						_ => 0,
					};
					let flight = Arc::new(Flight::default());
					owners.insert(owner.clone(), OwnerState::Discovering(Arc::clone(&flight)));
					drop(owners);
					self.spawn_discovery(
						connection,
						owner.clone(),
						previous_failures,
						Arc::clone(&flight),
					);
					flight
				}
			}
		};

		flight.wait().await;
		match self.owners.lock().expect("peer state lock poisoned").get(&owner) {
			Some(OwnerState::Ready(peer)) => Some(peer.clone()),
			_ => None,
		}
	}

	fn spawn_discovery(
		&self,
		connection: &zbus::Connection,
		owner: OwnedUniqueName,
		previous_failures: u32,
		flight: Arc<Flight>,
	) {
		let executor = connection.executor().clone();
		let connection = connection.clone();
		let owners = Arc::clone(&self.owners);
		executor
			.spawn(
				async move {
					let mut cleanup = DiscoveryCleanup {
						owners: Arc::clone(&owners),
						owner: owner.clone(),
						flight: Arc::clone(&flight),
						armed: true,
					};
					// Invalidation finishes the flight; dropping the losing discovery future cancels pending I/O.
					let result = futures_lite::future::or(
						async { Some(discover(connection, owner.clone()).await) },
						async {
							flight.wait().await;
							None
						},
					)
					.await;
					let Some(result) = result else {
						cleanup.armed = false;
						return;
					};
					{
						let mut map = owners.lock().expect("peer state lock poisoned");
						let still_current = matches!(
							map.get(&owner),
							Some(OwnerState::Discovering(current)) if Arc::ptr_eq(current, &flight)
						);
						if still_current {
							match result {
								DiscoveryResult::Ready(peer) => {
									map.insert(owner, OwnerState::Ready(peer));
								}
								DiscoveryResult::Unsupported => {
									map.insert(owner, OwnerState::Unsupported);
								}
								DiscoveryResult::MissingOwner(_) => {
									map.remove(&owner);
								}
								DiscoveryResult::Transient(message) => {
									#[cfg(feature = "tracing")]
									tracing::debug!(%owner, %message, "P2P discovery temporarily unavailable");
									#[cfg(not(feature = "tracing"))]
									let _ = message;
									let failures = previous_failures.saturating_add(1);
									map.insert(
										owner,
										OwnerState::Transient {
											failures,
											retry_at: Instant::now() + retry_delay(failures),
										},
									);
								}
							}
						}
					}
					flight.finish();
					cleanup.armed = false;
				},
				"P2PDiscoveryTask",
			)
			.detach();
	}

	/// Subscribes to `NameOwnerChanged` and spawns a non-blocking task that
	/// invalidates cached peers when their unique bus owner disconnects.
	pub(crate) async fn spawn_listener(&self, dbus_proxy: &DBusProxy<'static>) -> AtspiResult<()> {
		let mut stream = dbus_proxy.receive_name_owner_changed().await?;
		let peers = self.clone();
		dbus_proxy
			.inner()
			.connection()
			.executor()
			.spawn(
				async move {
					while let Some(signal) = stream.next().await {
						let Ok(args) = signal.args() else { continue };
						if let BusName::Unique(name) = args.name() {
							if args.new_owner().is_none() {
								peers.invalidate_owner(name);
							}
						}
					}
					#[cfg(feature = "tracing")]
					tracing::warn!("Peer listener task stopped, clearing peer cache.");
					peers.clear();
				},
				"P2PListenerTask",
			)
			.detach();
		Ok(())
	}

	fn invalidate_owner(&self, owner: &UniqueName<'_>) {
		let flight = match self
			.owners
			.lock()
			.expect("peer state lock poisoned")
			.remove(owner.as_str())
		{
			Some(OwnerState::Discovering(flight)) => Some(flight),
			_ => None,
		};
		if let Some(flight) = flight {
			flight.finish();
		}
	}

	fn clear(&self) {
		let flights: Vec<_> = self
			.owners
			.lock()
			.expect("peer state lock poisoned")
			.drain()
			.filter_map(|(_, state)| match state {
				OwnerState::Discovering(flight) => Some(flight),
				_ => None,
			})
			.collect();
		for flight in flights {
			flight.finish();
		}
	}
}

fn retry_delay(failures: u32) -> Duration {
	Duration::from_secs(match failures {
		1..=5 => 1_u64 << (failures - 1),
		_ => 30,
	})
}

#[cfg(feature = "tokio")]
async fn with_timeout<T>(duration: Duration, future: impl Future<Output = T>) -> Option<T> {
	tokio::time::timeout(duration, future).await.ok()
}

#[cfg(not(feature = "tokio"))]
async fn with_timeout<T>(duration: Duration, future: impl Future<Output = T>) -> Option<T> {
	futures_lite::future::or(async { Some(future.await) }, async {
		async_io::Timer::after(duration).await;
		None
	})
	.await
}

async fn discover(connection: zbus::Connection, owner: OwnedUniqueName) -> DiscoveryResult {
	with_timeout(DISCOVERY_DEADLINE, discover_inner(connection, owner))
		.await
		.unwrap_or_else(|| DiscoveryResult::Transient("peer discovery deadline exceeded".into()))
}

async fn discover_inner(connection: zbus::Connection, owner: OwnedUniqueName) -> DiscoveryResult {
	let builder = match ApplicationProxy::builder(&connection).destination(&owner) {
		Ok(builder) => builder,
		Err(error) => return DiscoveryResult::Transient(error.to_string()),
	};
	let proxy = match builder.cache_properties(CacheProperties::No).build().await {
		Ok(proxy) => proxy,
		Err(error) => return DiscoveryResult::Transient(error.to_string()),
	};
	let advertised = match proxy.get_application_bus_address().await {
		Ok(address) if address.is_empty() => return DiscoveryResult::Unsupported,
		Ok(address) => address,
		Err(error) => return classify_probe_error(&error),
	};
	let address = match Address::try_from(advertised.as_str()) {
		Ok(address) => address,
		Err(error) => return DiscoveryResult::Transient(error.to_string()),
	};
	let p2p_connection = match Builder::address(address.clone()) {
		Ok(builder) => match builder.p2p().build().await {
			Ok(connection) => connection,
			Err(error) => return DiscoveryResult::Transient(error.to_string()),
		},
		Err(error) => return DiscoveryResult::Transient(error.to_string()),
	};
	DiscoveryResult::Ready(Peer {
		unique_name: owner,
		well_known_name: None,
		socket_address: address,
		p2p_connection,
	})
}

fn classify_probe_error(error: &zbus::Error) -> DiscoveryResult {
	match error {
		zbus::Error::MethodError(name, _, _) => match name.as_str() {
			"org.freedesktop.DBus.Error.UnknownMethod"
			| "org.freedesktop.DBus.Error.UnknownInterface"
			| "org.freedesktop.DBus.Error.UnknownObject"
			| "org.freedesktop.DBus.Error.NotSupported"
			| "org.freedesktop.DBus.Error.AccessDenied" => DiscoveryResult::Unsupported,
			"org.freedesktop.DBus.Error.ServiceUnknown"
			| "org.freedesktop.DBus.Error.NameHasNoOwner" => {
				DiscoveryResult::MissingOwner(error.to_string())
			}
			_ => DiscoveryResult::Transient(error.to_string()),
		},
		zbus::Error::FDO(fdo) => match fdo.as_ref() {
			zbus::fdo::Error::UnknownMethod(_)
			| zbus::fdo::Error::UnknownInterface(_)
			| zbus::fdo::Error::UnknownObject(_)
			| zbus::fdo::Error::NotSupported(_)
			| zbus::fdo::Error::AccessDenied(_) => DiscoveryResult::Unsupported,
			zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => {
				DiscoveryResult::MissingOwner(error.to_string())
			}
			_ => DiscoveryResult::Transient(error.to_string()),
		},
		_ => DiscoveryResult::Transient(error.to_string()),
	}
}

/// Trait for P2P connection handling and lazy peer discovery.
pub trait P2P {
	/// Returns a P2P connected `AccessibleProxy` for `obj`, _if available_.
	/// If the application does not support P2P or discovery is unavailable,
	/// returns an `AccessibleProxy` using the shared accessibility bus connection.
	fn object_as_accessible(
		&'_ self,
		obj: &ObjectRefOwned,
	) -> impl Future<Output = AtspiResult<AccessibleProxy<'_>>>;

	/// Returns a P2P connected `AccessibleProxy` to the root accessible object for `name`, _if available_.
	/// If a direct connection is unavailable, returns an `AccessibleProxy` using the shared
	/// accessibility bus connection.
	fn bus_name_as_root_accessible(
		&'_ self,
		name: &BusName,
	) -> impl Future<Output = AtspiResult<AccessibleProxy<'_>>>;

	/// Returns a detached, unique-name-sorted snapshot of currently ready peers.
	fn peers(&self) -> Vec<Peer>;

	/// Returns a [`Peer`] by its bus name, lazily discovering it on first use.
	///
	/// Returns `Ok(None)` when the peer does not support P2P, is temporarily
	/// unavailable, or disconnects during discovery.
	fn get_peer(
		&'_ self,
		bus_name: &BusName<'_>,
	) -> impl Future<Output = AtspiResult<Option<Peer>>>;
}

impl P2P for crate::AccessibilityConnection {
	/// Returns a P2P connected `AccessibleProxy` for the object, _if available_.
	/// If the application does not support P2P, an `AccessibleProxy` with a bus connection is returned.
	///
	/// # Examples
	/// ```rust
	/// # use tokio_test::block_on;
	/// use zbus::names::UniqueName;
	/// use zbus::zvariant::ObjectPath;
	/// use atspi_proxies::accessible::AccessibleProxy;
	/// use atspi_common::ObjectRef;
	/// use atspi_connection::{P2P, Peer};
	/// use atspi_connection::AccessibilityConnection;
	///
	/// # block_on(async {
	/// let conn = AccessibilityConnection::new().await.unwrap();
	///
	/// let name = UniqueName::from_static_str_unchecked(":1.1");
	/// let path = ObjectPath::from_static_str_unchecked("/org/freedesktop/accessible/root");
	///
	/// let object_ref = ObjectRef::new_owned(name, path);
	/// let accessible_proxy = conn.object_as_accessible(&object_ref).await;
	/// assert!(
	///    accessible_proxy.is_ok(),
	///    "Failed to get accessible proxy: {:?}",
	///    accessible_proxy.err()
	/// );
	/// # });
	/// ```
	///
	/// Handling `ObjectRef::Null` case:
	///
	/// ```rust
	/// # use tokio_test::block_on;
	/// use atspi_proxies::accessible::AccessibleProxy;
	/// use atspi_common::{AtspiError, ObjectRef, ObjectRefOwned};
	/// use atspi_connection::P2P;
	/// use atspi_connection::AccessibilityConnection;
	///
	/// # block_on(async {
	/// let conn = AccessibilityConnection::new().await.unwrap();
	/// let object_ref = ObjectRef::Null;
	/// let object_ref = ObjectRefOwned::new(object_ref); // Assume we received this from `Accessible.Parent`
	///
	/// let res = conn.object_as_accessible(&object_ref).await;
	/// match res {
	///     Ok(proxy) => {
	///         // Use the proxy
	///         let _proxy: AccessibleProxy<'_> = proxy;
	///     }
	///     Err(AtspiError::NullRef(_msg)) => {
	///         // Handle null-reference case
	///     }
	///     Err(_other) => {
	///         // Handle other error types
	///     }
	/// }
	/// # });
	/// ```
	///
	/// # Errors
	/// If the method is called with a null-reference `ObjectRef`, it will return an `AtspiError::NullRef`.
	/// Users should ensure that the `ObjectRef` is non-null before calling this method or handle the result.
	/// Returns an error if the `AccessibleProxy` cannot be created or if the object path is invalid.
	async fn object_as_accessible(&self, obj: &ObjectRefOwned) -> AtspiResult<AccessibleProxy<'_>> {
		if obj.is_null() {
			return Err(AtspiError::NullRef(
				"`p2p::object_as_accessible` called with null-reference ObjectRef",
			));
		}

		let owner = OwnedUniqueName::from(obj.name().ok_or(AtspiError::MissingName)?.to_owned());
		let peer = self.peers.get_for_owner(self.connection(), owner.clone()).await;
		let conn = peer.as_ref().map_or_else(|| self.connection(), Peer::connection);

		AccessibleProxy::builder(conn)
			.destination(owner)?
			.path(obj.path())?
			.cache_properties(CacheProperties::No)
			.build()
			.await
			.map_err(Into::into)
	}

	/// Returns a P2P connected [`AccessibleProxy`] to the root accessible object for the given bus name _if available_.
	/// If the P2P connection is not available, it returns an `AccessibleProxy` with a bus connection.
	///
	/// # Examples
	///
	/// ```rust
	/// # use tokio_test::block_on;
	/// use zbus::names::BusName;
	/// use atspi_proxies::accessible::AccessibleProxy;
	/// use atspi_common::ObjectRef;
	/// use atspi_connection::{AccessibilityConnection, P2P};
	///
	/// # block_on(async {
	///   let conn = AccessibilityConnection::new().await.unwrap();
	///   let bus_name = BusName::from_static_str("org.a11y.atspi.Registry").unwrap();
	///   let _accessible_proxy = conn.bus_name_as_root_accessible(&bus_name).await.unwrap();
	///   // Use the accessible proxy as needed
	/// # });
	/// ```
	///
	/// # Errors
	/// In case of an invalid connection or object path, or if resolving a well-known name fails
	/// due to a bus communication error.
	async fn bus_name_as_root_accessible(
		&'_ self,
		name: &BusName<'_>,
	) -> AtspiResult<AccessibleProxy<'_>> {
		let peer = match name {
			BusName::Unique(owner) => {
				self.peers
					.get_for_owner(self.connection(), owner.to_owned().into())
					.await
			}
			BusName::WellKnown(well_known) => {
				match self
					.dbus_proxy
					.get_name_owner(BusName::WellKnown(well_known.clone()))
					.await
				{
					Ok(owner) => self.peers.get_for_owner(self.connection(), owner).await,
					Err(zbus::fdo::Error::NameHasNoOwner(_)) => None,
					Err(error) => return Err(error.into()),
				}
			}
		};

		let (conn, destination) = match &peer {
			Some(peer) => (peer.connection(), BusName::Unique(peer.unique_name().as_ref())),
			None => (self.connection(), name.clone()),
		};

		AccessibleProxy::builder(conn)
			.path(ACCESSIBLE_ROOT_PATH)?
			.destination(destination.to_owned())?
			.cache_properties(CacheProperties::No)
			.build()
			.await
			.map_err(Into::into)
	}

	/// Get a snapshot of currently connected P2P capable peers.
	///
	/// # Examples
	/// ```rust
	/// # use tokio_test::block_on;
	/// use atspi_connection::{AccessibilityConnection, P2P};
	///
	/// # block_on(async {
	///   let conn = AccessibilityConnection::new().await.unwrap();
	///   for peer in conn.peers() {
	///       println!("Peer: {} at {}", peer.unique_name(), peer.socket_address());
	///   }
	/// # });
	/// ```
	fn peers(&self) -> Vec<Peer> {
		self.peers.snapshot()
	}

	/// Returns a [`Peer`] by its bus name, lazily discovering it on first use.
	///
	/// # Examples
	/// ```rust
	/// # use tokio_test::block_on;
	/// use atspi_connection::{AccessibilityConnection, P2P, Peer};
	/// use zbus::names::BusName;
	///
	/// # block_on(async {
	///   let a11y = AccessibilityConnection::new().await.unwrap();
	///   let bus_name = BusName::from_static_str(":1.42").unwrap();
	///   let _peer: Option<Peer> = a11y.get_peer(&bus_name).await.unwrap();
	/// # });
	/// ```
	///
	/// # Errors
	/// Returns an error if resolving a well-known bus name fails.
	async fn get_peer(&self, bus_name: &BusName<'_>) -> AtspiResult<Option<Peer>> {
		let (owner, alias) = match bus_name {
			BusName::Unique(owner) => (OwnedUniqueName::from(owner.clone()), None),
			BusName::WellKnown(name) => {
				let owner = self
					.dbus_proxy
					.get_name_owner(BusName::WellKnown(name.clone()))
					.await?;
				(owner, Some(OwnedWellKnownName::from(name.clone())))
			}
		};

		Ok(self
			.peers
			.get_for_owner(self.connection(), owner)
			.await
			.map(|peer| peer.for_alias(alias)))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::atomic::{AtomicUsize, Ordering};
	use zbus::names::WellKnownName;

	enum Capability {
		Address(String),
		AccessDenied,
		Failed,
		Silent,
	}

	struct TestApplication {
		capability: Capability,
		probes: Arc<AtomicUsize>,
		delay: Duration,
	}

	#[zbus::interface(name = "org.a11y.atspi.Application")]
	impl TestApplication {
		async fn get_application_bus_address(&self) -> zbus::fdo::Result<String> {
			self.probes.fetch_add(1, Ordering::SeqCst);
			if !self.delay.is_zero() {
				sleep(self.delay).await;
			}
			match &self.capability {
				Capability::Address(address) => Ok(address.clone()),
				Capability::AccessDenied => {
					Err(zbus::fdo::Error::AccessDenied("confined application".into()))
				}
				Capability::Failed => Err(zbus::fdo::Error::Failed("probe failed".into())),
				Capability::Silent => std::future::pending().await,
			}
		}
	}

	struct TestAccessible(&'static str);

	#[zbus::interface(name = "org.a11y.atspi.Accessible")]
	impl TestAccessible {
		fn get_role_name(&self) -> &'static str {
			self.0
		}
	}

	#[cfg(feature = "tokio")]
	async fn sleep(duration: Duration) {
		tokio::time::sleep(duration).await;
	}

	#[cfg(not(feature = "tokio"))]
	async fn sleep(duration: Duration) {
		async_io::Timer::after(duration).await;
	}

	async fn bounded<T>(future: impl Future<Output = T>) -> T {
		with_timeout(Duration::from_secs(5), future)
			.await
			.expect("test operation exceeded five seconds")
	}

	async fn wait_until(mut condition: impl FnMut() -> bool) {
		bounded(async {
			while !condition() {
				sleep(Duration::from_millis(2)).await;
			}
		})
		.await;
	}

	async fn application(capability: Capability) -> (zbus::Connection, Arc<AtomicUsize>) {
		application_delayed(capability, Duration::ZERO).await
	}

	async fn application_delayed(
		capability: Capability,
		delay: Duration,
	) -> (zbus::Connection, Arc<AtomicUsize>) {
		let probes = Arc::new(AtomicUsize::new(0));
		let connection = Builder::session()
			.unwrap()
			.serve_at(
				ACCESSIBLE_ROOT_PATH,
				TestApplication { capability, delay, probes: Arc::clone(&probes) },
			)
			.unwrap()
			.serve_at(ACCESSIBLE_ROOT_PATH, TestAccessible("shared"))
			.unwrap()
			.build()
			.await
			.unwrap();
		(connection, probes)
	}

	async fn test_a11y_connection() -> crate::AccessibilityConnection {
		crate::AccessibilityConnection::from_address(
			std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap().parse().unwrap(),
		)
		.await
		.unwrap()
	}

	#[cfg(unix)]
	struct PeerSocket {
		listener: async_io::Async<std::os::unix::net::UnixListener>,
		directory: std::path::PathBuf,
	}

	#[cfg(unix)]
	impl PeerSocket {
		fn new() -> Self {
			let directory =
				std::env::temp_dir().join(format!("atspi-peer-{}", zbus::Guid::generate()));
			std::fs::create_dir(&directory).unwrap();
			let listener = std::os::unix::net::UnixListener::bind(directory.join("peer")).unwrap();
			Self { listener: async_io::Async::new(listener).unwrap(), directory }
		}

		fn address(&self) -> String {
			format!("unix:path={}", self.directory.join("peer").display())
		}

		async fn accept(&self) -> std::os::unix::net::UnixStream {
			self.listener
				.read_with(std::os::unix::net::UnixListener::accept)
				.await
				.unwrap()
				.0
		}
	}

	#[cfg(unix)]
	impl Drop for PeerSocket {
		fn drop(&mut self) {
			let _ = std::fs::remove_file(self.directory.join("peer"));
			let _ = std::fs::remove_dir(&self.directory);
		}
	}

	#[cfg(unix)]
	async fn expect_closed(socket: std::os::unix::net::UnixStream) {
		use std::io::Read;
		let socket = async_io::Async::new(socket).unwrap();
		bounded(async {
			let mut buffer = [0; 1024];
			while socket.read_with(|mut socket| socket.read(&mut buffer)).await.unwrap() != 0 {}
		})
		.await;
	}

	#[cfg(unix)]
	#[test]
	fn direct_discovery_routes_over_p2p_tracks_aliases_and_invalidates_on_exit() {
		tokio_test::block_on(bounded(async {
			let socket = PeerSocket::new();
			let (server, probes) = application(Capability::Address(socket.address())).await;
			let conn = test_a11y_connection().await;
			let name = BusName::Unique(server.unique_name().unwrap().as_ref());
			let serve = async {
				let stream = socket.accept().await;
				stream.set_nonblocking(true).unwrap();
				// zbus expects std or Tokio UnixStream depending on feature unification.
				#[allow(clippy::useless_conversion)]
				let builder = Builder::unix_stream(stream.try_into().unwrap());
				builder
					.server(zbus::Guid::generate())
					.unwrap()
					.p2p()
					.serve_at(ACCESSIBLE_ROOT_PATH, TestAccessible("direct"))
					.unwrap()
					.build()
					.await
					.unwrap()
			};
			let (direct, proxy) =
				futures_lite::future::zip(serve, conn.bus_name_as_root_accessible(&name)).await;
			assert_eq!(proxy.unwrap().get_role_name().await.unwrap(), "direct");
			assert_eq!(conn.peers().len(), 1);
			assert_eq!(conn.peers()[0].well_known_name(), None);
			assert_eq!(probes.load(Ordering::SeqCst), 1);

			// Well-known lookups share the canonical peer and report their requested alias.
			for alias_str in ["org.example.AtspiFirst", "org.example.AtspiSecond"] {
				let alias = WellKnownName::try_from(alias_str).unwrap();
				server.request_name(alias.clone()).await.unwrap();
				let peer = conn
					.get_peer(&BusName::WellKnown(alias.clone()))
					.await
					.unwrap()
					.unwrap();
				assert_eq!(peer.well_known_name().map(|w| w.as_str()), Some(alias_str));
				// Releasing a well-known alias must not drop the still-living owner's P2P peer.
				server.release_name(alias).await.unwrap();
			}
			assert_eq!(probes.load(Ordering::SeqCst), 1);
			assert_eq!(conn.peers().len(), 1);

			// Disconnecting the owner removes the cached peer via NameOwnerChanged.
			direct.close().await.unwrap();
			server.close().await.unwrap();
			wait_until(|| conn.peers().is_empty()).await;
		}));
	}

	#[test]
	fn listener_drains_churn_without_probing_untargeted_clients() {
		tokio_test::block_on(bounded(async {
			let conn = test_a11y_connection().await;
			let (silent, probes) = application(Capability::Silent).await;
			// Cache a marker peer so we can observe the listener draining past the churn.
			let (marker, _) = application(Capability::Address(String::new())).await;
			let marker_owner = marker.unique_name().unwrap().clone();
			assert!(conn
				.get_peer(&BusName::Unique(marker_owner.as_ref()))
				.await
				.unwrap()
				.is_none());
			assert!(conn.peers.owners.lock().unwrap().contains_key(marker_owner.as_str()));

			// Exceed zbus's 64-message match-rule queue with a silent client present.
			for index in 0..80 {
				let alias = format!("org.example.AtspiChurn{index}");
				silent.request_name(alias.as_str()).await.unwrap();
				silent.release_name(alias.as_str()).await.unwrap();
			}
			marker.close().await.unwrap();
			wait_until(|| !conn.peers.owners.lock().unwrap().contains_key(marker_owner.as_str()))
				.await;
			assert!(conn.dbus_proxy.list_names().await.is_ok());
			assert_eq!(probes.load(Ordering::SeqCst), 0);
		}));
	}

	#[test]
	fn unavailable_and_inaccessible_capabilities_fall_back_and_cache() {
		tokio_test::block_on(bounded(async {
			let conn = test_a11y_connection().await;
			for (capability, expect_unsupported) in [
				(Capability::Address(String::new()), true),
				(Capability::AccessDenied, true),
				(Capability::Address("not a dbus address".into()), false),
				(Capability::Address("unix:path=/nonexistent/atspi-peer".into()), false),
				(Capability::Failed, false),
			] {
				let (server, probes) = application(capability).await;
				let owner = server.unique_name().unwrap().clone();
				let name = BusName::Unique(owner.as_ref());
				for _ in 0..2 {
					let proxy = conn.bus_name_as_root_accessible(&name).await.unwrap();
					assert_eq!(proxy.get_role_name().await.unwrap(), "shared");
				}
				assert_eq!(probes.load(Ordering::SeqCst), 1);
				{
					let owners = conn.peers.owners.lock().unwrap();
					assert!(if expect_unsupported {
						matches!(owners.get(owner.as_str()), Some(OwnerState::Unsupported))
					} else {
						matches!(owners.get(owner.as_str()), Some(OwnerState::Transient { .. }))
					});
				}
				if expect_unsupported {
					conn.peers.invalidate_owner(&owner.as_ref());
					let proxy = conn.bus_name_as_root_accessible(&name).await.unwrap();
					assert_eq!(proxy.get_role_name().await.unwrap(), "shared");
					assert_eq!(probes.load(Ordering::SeqCst), 2);
				}
			}

			// Nonexistent owners must not accumulate negative cache entries.
			let missing = BusName::try_from(":1.99999999").unwrap();
			assert!(conn.get_peer(&missing).await.unwrap().is_none());
			assert!(!conn.peers.owners.lock().unwrap().contains_key(":1.99999999"));

			// Unowned well-known names fall back cleanly to the shared bus.
			let unowned = BusName::try_from("org.example.AtspiDoesNotExist").unwrap();
			assert!(conn.bus_name_as_root_accessible(&unowned).await.is_ok());
			assert!(conn.peers().is_empty());
		}));
	}

	#[cfg(unix)]
	#[test]
	fn total_discovery_deadline_closes_silent_socket_and_falls_back() {
		tokio_test::block_on(bounded(async {
			let socket = PeerSocket::new();
			let (server, probes) = application_delayed(
				Capability::Address(socket.address()),
				Duration::from_millis(650),
			)
			.await;
			let conn = test_a11y_connection().await;
			let name = BusName::Unique(server.unique_name().unwrap().as_ref());
			let start = Instant::now();
			let mut lookup = Box::pin(conn.bus_name_as_root_accessible(&name));
			assert!(futures_lite::future::poll_once(&mut lookup).await.is_none());
			let accepted = socket.accept().await;
			assert_eq!(lookup.await.unwrap().get_role_name().await.unwrap(), "shared");
			assert!(
				start.elapsed() < Duration::from_millis(1400),
				"probe must not reset direct-build deadline"
			);
			expect_closed(accepted).await;
			assert!(conn.get_peer(&name).await.unwrap().is_none());
			assert_eq!(probes.load(Ordering::SeqCst), 1);
		}));
	}

	#[test]
	fn silent_probe_coalesces_across_caller_drop_and_bounds_try_from_bus_name() {
		tokio_test::block_on(bounded(async {
			let (server, probes) = application(Capability::Silent).await;
			let conn = test_a11y_connection().await;
			let name = BusName::Unique(server.unique_name().unwrap().as_ref());

			let mut first = Box::pin(conn.get_peer(&name));
			assert!(futures_lite::future::poll_once(&mut first).await.is_none());
			wait_until(|| probes.load(Ordering::SeqCst) == 1).await;
			drop(first);

			// Second caller joins the in-flight attempt and falls back after the deadline.
			let proxy = conn.bus_name_as_root_accessible(&name).await.unwrap();
			assert_eq!(proxy.get_role_name().await.unwrap(), "shared");
			assert_eq!(probes.load(Ordering::SeqCst), 1);

			// Immediate constructor shares the same discovery deadline.
			let err = Peer::try_from_bus_name(name, conn.connection()).await.unwrap_err();
			assert!(err.to_string().contains("deadline"));
		}));
	}

	#[cfg(unix)]
	#[test]
	fn invalidation_and_clear_cancel_silent_handshakes_immediately() {
		tokio_test::block_on(bounded(async {
			for clear in [false, true] {
				let socket = PeerSocket::new();
				let (server, _) = application(Capability::Address(socket.address())).await;
				let client = zbus::Connection::session().await.unwrap();
				let peers = Peers::default();
				let owner = server.unique_name().unwrap().to_owned();
				let mut lookup = Box::pin(peers.get_for_owner(&client, owner.clone()));
				assert!(futures_lite::future::poll_once(&mut lookup).await.is_none());
				let accepted = socket.accept().await;
				drop(lookup);
				let start = Instant::now();
				if clear {
					peers.clear();
				} else {
					peers.invalidate_owner(&owner.as_ref());
				}
				expect_closed(accepted).await;
				assert!(
					start.elapsed() < Duration::from_millis(500),
					"invalidation must cancel I/O without waiting for the deadline"
				);
				assert!(peers.snapshot().is_empty());
			}
		}));
	}
}
