//! Extends the `AccessibilityConnection` with P2P capabilities.
//!
//! # Considerations on using executors and P2P
//!
//! [`AccessibilityConnection::new`](crate::AccessibilityConnection::new) keeps the
//! accessibility bus connection open and starts one task to listen for peers joining
//! or leaving the bus. Each connected [`Peer`] has its own direct D-Bus connection.
//! Proxies for objects in that peer reuse the connection, so opening more proxies
//! for the same application does not open more sockets.
//!
//! Each additional peer costs a socket and connection-handling tasks. In zbus 6
//! those tasks can share a runtime across peers. With the `tokio` feature enabled
//! and a Tokio runtime active, the connections and the peer listener use Tokio.
//! Otherwise they use zruntime. For example, when another executor such as smol
//! drives the application, zbus uses the process-wide shared zruntime. On Linux,
//! one helper thread can drive that runtime for all those connections. See
//! [`SharedRuntime::current`](https://docs.rs/zruntime/0.2.4/zruntime/struct.Runtime.html#method.current)
//! for how zruntime selects and drives the shared runtime.

use atspi_common::{object_ref::ObjectRefOwned, AtspiError, ACCESSIBLE_ROOT_PATH};
use atspi_proxies::{
	accessible::{AccessibleProxy, ObjectRefExt},
	application::{self, ApplicationProxy},
	proxy_ext::ProxyExt,
	registry::RegistryProxy,
};
use futures_lite::stream::StreamExt;
use std::{
	collections::HashSet,
	future::Future,
	sync::{Arc, Mutex},
	time::Duration,
};
use zbus::{
	conn::Builder,
	fdo::DBusProxy,
	names::{
		BusName, OwnedBusName, OwnedUniqueName, OwnedWellKnownName, UniqueName, WellKnownName,
	},
	proxy::{CacheProperties, Defaults},
	Address, ObjectPath,
};

#[cfg(feature = "tracing")]
use tracing::{debug, error, info, warn};

/// Stands in for the `tracing` macros when the `tracing` feature is disabled.
///
/// `format_args!` checks the message and uses its arguments, so call sites need neither
/// a `cfg` attribute nor an `unused_variables` exemption. Nothing is formatted at runtime.
#[cfg(not(feature = "tracing"))]
macro_rules! noop_log {
	($($arg:tt)*) => {{
		let _ = format_args!($($arg)*);
	}};
}
#[cfg(not(feature = "tracing"))]
use {noop_log as debug, noop_log as error, noop_log as info, noop_log as warn};

// Warns through `tracing`, or on stderr in debug builds without it.
#[cfg(not(any(feature = "tracing", debug_assertions)))]
use noop_log as warn_or_eprintln;
#[cfg(all(debug_assertions, not(feature = "tracing")))]
use std::eprintln as warn_or_eprintln;
#[cfg(feature = "tracing")]
use tracing::warn as warn_or_eprintln;

use crate::AtspiResult;

/// How long an application may take to answer while a [`Peer`] is being created.
const PEER_TIMEOUT: Duration = Duration::from_secs(1);

/// Awaits `future`, or fails with a timed-out [`AtspiError::IO`] once [`PEER_TIMEOUT`] has passed.
async fn with_timeout<T, E>(future: impl Future<Output = Result<T, E>>) -> AtspiResult<T>
where
	AtspiError: From<E>,
{
	let runtime = zruntime::SharedRuntime::current()?;
	let output = runtime
		.timeout(PEER_TIMEOUT, future)
		.await
		.map_err(std::io::Error::from)?;
	Ok(output?)
}

/// Whether `err` is the bus saying that the name a method call went to has no owner.
fn is_service_unknown(err: &AtspiError) -> bool {
	let AtspiError::Zbus(zbus::Error::FDO(err)) = err else {
		return false;
	};
	matches!(**err, zbus::fdo::Error::ServiceUnknown(_))
}

/// Represents a peer with the name, path and connection for the P2P peer.
#[derive(Clone, Debug)]
pub struct Peer {
	unique_name: OwnedUniqueName,
	well_known_name: Option<OwnedWellKnownName>,
	socket_address: Address,
	p2p_connection: zbus::Connection,
}

impl Peer {
	/// Creates a new `Peer` with the given bus name and socket path.
	///
	/// # Note
	/// This function is intended for use in building the initial list of peers.
	///
	/// If given a `UniqueName`, it will check if the peer also owns a well-known name.
	/// If given a `WellKnownName`, it will query the D-Bus for the unique name of the peer.
	///
	/// # Errors
	/// - `DBusProxy` cannot be created.
	/// - The socket address cannot be parsed.
	///
	pub(crate) async fn try_new<B, S>(
		bus_name: B,
		socket: S,
		conn: &zbus::Connection,
	) -> Result<Self, AtspiError>
	where
		B: Into<OwnedBusName>,
		S: TryInto<Address>,
	{
		let dbus_proxy = DBusProxy::new(conn).await?;
		let owned_bus_name: OwnedBusName = bus_name.into();

		let socket_address = socket
			.try_into()
			.map_err(|_| AtspiError::ParseError("Invalid address string"))?;

		// A `Peer` instance requires a unique name which may or may not have a well-known name.
		// We can build a `Peer` instance from either a unique name or a well-known name.
		// If the argument name is a unique name, we look up whether this peer also owns a well-known name.
		// If the argument name is a well-known name, we _must_ get its unique owner too to create a `Peer`.
		let (unique_name, well_known_name) = match owned_bus_name.inner() {
			BusName::Unique(name) => {
				// The argument name is the mandatory `UniqueName`, we do want check whether this peer also owns a well-known name.
				let owned_well_known_name = Self::well_known_name_of(name, &dbus_proxy).await?;
				let owned_unique_name = OwnedUniqueName::from(name.clone());
				(owned_unique_name, owned_well_known_name)
			}
			BusName::WellKnown(well_known_name) => {
				let bus_name = BusName::from(well_known_name.clone());
				let owned_unique_name = dbus_proxy.get_name_owner(bus_name).await?;
				let owned_well_known_name = OwnedWellKnownName::from(well_known_name.clone());
				(owned_unique_name, Some(owned_well_known_name))
			}
		};

		let p2p_connection =
			with_timeout(Builder::address(socket_address.clone()).p2p().build()).await?;

		Ok(Peer { unique_name, well_known_name, socket_address, p2p_connection })
	}

	/// Returns the first well-known name on the bus that is owned by `unique_name`, if any.
	///
	/// D-Bus does not let us query which well-known names a unique name owns,
	/// so we query the owner of each well-known name until one matches.
	async fn well_known_name_of(
		unique_name: &UniqueName<'_>,
		dbus_proxy: &DBusProxy<'_>,
	) -> AtspiResult<Option<OwnedWellKnownName>> {
		// Get all well-known names from D-Bus
		let well_known_names: Vec<OwnedWellKnownName> = dbus_proxy
			.list_names()
			.await?
			.into_iter()
			.filter_map(|name| {
				let BusName::WellKnown(well_known_name) = name.inner() else {
					return None;
				};
				Some(OwnedWellKnownName::from(well_known_name.clone()))
			})
			.collect();

		for well_known_name in well_known_names {
			let bus_name = BusName::from(well_known_name.clone());

			// Note: not all well-known names on the bus will have an accessible owner.
			// For instance, the `org.freedesktop.DBus` well-known name does not have an accessible connection.
			let Ok(owner) = dbus_proxy.get_name_owner(bus_name).await else {
				continue;
			};
			if &owner == unique_name {
				return Ok(Some(well_known_name));
			}
		}

		Ok(None)
	}

	/// Returns the bus name of the peer.
	#[must_use]
	pub fn unique_name(&self) -> &OwnedUniqueName {
		&self.unique_name
	}

	/// Returns the well-known bus name of the peer, if it has one.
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
	#[must_use]
	pub fn connection(&self) -> &zbus::Connection {
		&self.p2p_connection
	}

	/// Try to create a new `Peer` from a bus name.
	///
	/// # Errors
	/// Returns an error if the application proxy cannot be created or if it does not support `get_application_bus_address`.\
	/// A non-existent bus name will also return an error.
	pub async fn try_from_bus_name(
		bus_name: BusName<'_>,
		conn: &zbus::Connection,
	) -> AtspiResult<Self> {
		// Get the application proxy for the bus name
		// ApplicationProxy has a valid default path.
		let application_proxy = ApplicationProxy::builder(conn)
			.destination(&bus_name)
			.cache_properties(CacheProperties::No)
			.build()
			.await?;

		let socket_path = with_timeout(application_proxy.get_application_bus_address()).await?;
		Self::try_new(bus_name, socket_path.as_str(), conn).await
	}

	/// Returns a [`Proxies`][atspi_proxies::proxy_ext::Proxies] object for the given object path.\
	/// A `Proxies` object is used to obtain any of the proxies the object supports.
	///
	/// # Errors
	/// On invalid object path.
	pub async fn proxies(
		&'_ self,
		path: &ObjectPath<'_>,
	) -> AtspiResult<atspi_proxies::proxy_ext::Proxies<'_>> {
		let accessible_proxy = AccessibleProxy::builder(&self.p2p_connection)
			.path(path.to_owned())
			.destination(&self.unique_name)
			.cache_properties(CacheProperties::No)
			.build()
			.await?;

		accessible_proxy.proxies().await
	}

	/// Returns an `AccessibleProxy` for the root accessible object of the peer.
	///
	/// # Errors
	/// In case of an invalid connection.
	pub async fn as_root_accessible_proxy(&self) -> AtspiResult<AccessibleProxy<'_>> {
		let bus_name = self.unique_name.as_ref();
		AccessibleProxy::builder(&self.p2p_connection)
			.path(ACCESSIBLE_ROOT_PATH)
			.destination(bus_name)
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
		let path = obj.path();
		let bus_name = self.unique_name.as_ref();
		AccessibleProxy::builder(&self.p2p_connection)
			.path(path)
			.destination(bus_name)
			.cache_properties(CacheProperties::No)
			.build()
			.await
			.map_err(AtspiError::from)
	}

	fn matches_name(&self, name: &BusName) -> bool {
		match name {
			BusName::Unique(unique_name) => unique_name == self.unique_name(),
			// one is an Option<OwnedT> the other is Borrowed
			BusName::WellKnown(well_known_name) => {
				self.well_known_name().is_some_and(|w| w == well_known_name)
			}
		}
	}
}

// A trait is needed to extend functionality on `BusName` for P2P address lookup.
pub(crate) trait BusNameExt {
	/// Looks up a `BusName`'s P2P address, if available.
	async fn get_p2p_address(&self, conn: &zbus::Connection) -> AtspiResult<Address>;
}

impl BusNameExt for BusName<'_> {
	async fn get_p2p_address(&self, conn: &zbus::Connection) -> AtspiResult<Address> {
		// This relies on the default path for `ApplicationProxy`.
		let application_proxy = application::ApplicationProxy::builder(conn)
			.destination(self)
			.cache_properties(CacheProperties::No)
			.build()
			.await?;

		let address = application_proxy.get_application_bus_address().await.map_err(|e| {
			AtspiError::Owned(format!("Failed to get application bus address for {self}: {e}"))
		})?;

		Address::try_from(address.as_str())
			.map_err(|_| AtspiError::ParseError("Invalid address string"))
	}
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Peers {
	peers: Arc<Mutex<Vec<Peer>>>,
	/// The names that were looked up and do not offer a P2P connection.
	without_p2p: Arc<Mutex<HashSet<BusName<'static>>>>,
}

impl Peers {
	/// Returns a `Peers` containing the initial peers that support P2P connections.
	///
	/// # Note
	/// Intended for internal use with `AccessibilityConnection::new()`.
	///
	/// # Errors
	/// This function can return an error in the following cases:
	/// - the `AccessibleProxy` to the registry cannot be created.
	/// - the registry returns an error when querying for children.
	///
	/// Applications that cannot be queried are skipped: a single inaccessible
	/// application (e.g. one whose security policy denies access to its
	/// D-Bus interfaces) must not prevent establishing the connection.
	pub(crate) async fn initialize_peers(conn: &zbus::Connection) -> AtspiResult<Self> {
		let registry_well_known_name = RegistryProxy::DESTINATION
			.as_ref()
			.expect("RegistryProxy `default_destination` is not set");
		let reg_accessible = AccessibleProxy::builder(conn)
			.path(ACCESSIBLE_ROOT_PATH)
			.destination(registry_well_known_name)
			.cache_properties(CacheProperties::No)
			.build()
			.await?;

		let accessible_applications = reg_accessible.get_children().await?;
		let mut peers = Vec::with_capacity(accessible_applications.len());

		for app in accessible_applications {
			let app_name = app.name_as_str();

			// An application may refuse to answer our queries (e.g. a
			// snap-confined application whose AppArmor profile denies
			// `org.a11y.atspi.Accessible.GetInterfaces` to unconfined peers).
			// Skip it instead of failing the whole initialization; this mirrors
			// the tolerance below for `Peer::try_new`.
			let address = match Self::application_bus_address(&app, conn).await {
				Ok(Some(address)) => address,
				// The application does not support P2P connections.
				Ok(None) => continue,
				Err(e) => {
					warn_or_eprintln!("Skipping inaccessible application {app_name:?}: {e}");
					continue;
				}
			};
			let Some(name) = app.name() else {
				continue;
			};
			let bus_name = BusName::from(name.clone());

			match Peer::try_new(bus_name, address.as_str(), conn).await {
				Ok(peer) => peers.push(peer),

				Err(e) => {
					warn_or_eprintln!("Failed to create peer for {app_name:?}: {e}");
				}
			}
		}

		Ok(Peers { peers: Arc::new(Mutex::new(peers)), ..Self::default() })
	}

	/// Returns the P2P bus address of an application, or `None` if it does not have one.
	async fn application_bus_address(
		app: &ObjectRefOwned,
		conn: &zbus::Connection,
	) -> AtspiResult<Option<String>> {
		let accessible_proxy = app.as_accessible_proxy(conn).await?;
		let proxies = accessible_proxy.proxies().await?;
		let application_proxy = proxies.application().await?;

		// Does the application support P2P connections?
		Ok(application_proxy.get_application_bus_address().await.ok())
	}

	/// Returns a [`Peer`] by its bus name.
	fn get_peer(&self, bus_name: &BusName<'_>) -> Option<Peer> {
		let peers = self.peers.lock().expect("already locked by current thread");

		let matched = match bus_name {
			BusName::Unique(unique_name) => {
				peers.iter().find(|peer| peer.unique_name() == unique_name)
			}
			BusName::WellKnown(well_known_name) => {
				let owned_well_known_name = OwnedWellKnownName::from(well_known_name.clone());
				peers
					.iter()
					.find(|peer| peer.well_known_name() == Some(&owned_well_known_name))
			}
		};
		matched.cloned()
	}

	/// Returns the P2P connection of the [`Peer`] with the given bus name, if there is one.
	fn connection_for(&self, bus_name: &BusName<'_>) -> Option<zbus::Connection> {
		let peers = self.peers.lock().expect("lock already held by current thread");

		// `Connection` has a cheap `Arc` clone.
		peers
			.iter()
			.find(|peer| peer.matches_name(bus_name))
			.map(|peer| peer.connection().clone())
	}

	/// Returns the P2P connection of the peer with the given bus name, if it offers one.
	///
	/// A peer that is not in the list of peers yet is connected to first.
	async fn connection_or_connect(
		&self,
		bus_name: &BusName<'_>,
		conn: &zbus::Connection,
	) -> Option<zbus::Connection> {
		if let Some(connection) = self.connection_for(bus_name) {
			return Some(connection);
		}
		let peer = self.connect(bus_name, conn).await?;
		Some(peer.connection().clone())
	}

	/// Connects to the peer with the given bus name and adds it to the list of peers.
	///
	/// Returns `None` if the peer does not offer a P2P connection.
	async fn connect(&self, bus_name: &BusName<'_>, conn: &zbus::Connection) -> Option<Peer> {
		let name = bus_name.to_owned();
		if self
			.without_p2p
			.lock()
			.expect("lock already held by current thread")
			.contains(&name)
		{
			return None;
		}

		let peer = match Peer::try_from_bus_name(bus_name.clone(), conn).await {
			Ok(peer) => peer,
			Err(err) => {
				debug!("No P2P connection to {bus_name}: {err}");
				// A name that has left the bus has no `NameOwnerChanged` left to forget it by.
				if !is_service_unknown(&err) {
					let mut without_p2p =
						self.without_p2p.lock().expect("lock already held by current thread");
					without_p2p.insert(name);
				}
				return None;
			}
		};

		let mut peers = self.peers.lock().expect("lock already held by current thread");
		// Another lookup may have added the peer while this one was connecting to it.
		if let Some(known) = peers.iter().find(|known| known.matches_name(bus_name)) {
			return Some(known.clone());
		}
		peers.push(peer.clone());
		Some(peer)
	}

	/// Returns the inner `Arc<Mutex<Vec<Peer>>>`.
	fn inner(&self) -> Arc<Mutex<Vec<Peer>>> {
		Arc::clone(&self.peers)
	}

	/// Inserts a new `Peer` into the list of peers.
	async fn insert_unique(
		&self,
		unique_name: &zbus::names::UniqueName<'_>,
		conn: &zbus::Connection,
	) -> AtspiResult<()> {
		let bus_name = BusName::Unique(unique_name.as_ref());
		let address = bus_name.get_p2p_address(conn).await?;
		let p2p_connection = Builder::address(address.clone()).p2p().build().await?;

		let unique_name = OwnedUniqueName::from(unique_name.clone());

		let peer =
			Peer { unique_name, well_known_name: None, socket_address: address, p2p_connection };

		let mut guard = self.peers.lock().expect("lock already held by current thread");
		guard.push(peer);
		Ok(())
	}

	/// Removes a `Peer` from the list of peers by its unique name.
	fn remove_unique(&self, unique_name: &zbus::names::UniqueName<'_>) {
		let mut peers = self.peers.lock().expect("lock already held by current thread");
		peers.retain(|peer| peer.unique_name() != unique_name);
	}

	/// Inserts a new `Peer` with a well-known name into the list of peers.
	async fn insert_well_known(
		&self,
		well_known_name: &WellKnownName<'_>,
		name_owner: &UniqueName<'_>,
		conn: &zbus::Connection,
	) -> AtspiResult<()> {
		let bus_name = BusName::WellKnown(well_known_name.clone());
		let address = bus_name.get_p2p_address(conn).await?;
		let p2p_connection = Builder::address(address.clone()).p2p().build().await?;

		let well_known_name = OwnedWellKnownName::from(well_known_name.clone());
		let unique_name = OwnedUniqueName::from(name_owner.clone());

		let peer = Peer {
			unique_name,
			well_known_name: Some(well_known_name),
			socket_address: address,
			p2p_connection,
		};

		let mut guard = self.peers.lock().expect("lock already held by current thread");
		guard.push(peer);
		Ok(())
	}

	/// Removes a `Peer` with a well-known name from the list of peers.
	fn remove_well_known(&self, well_known_name: &WellKnownName<'_>, name_owner: &UniqueName<'_>) {
		let mut peers = self.peers.lock().expect("lock already held by current thread");
		let owned_well_known_name = OwnedWellKnownName::from(well_known_name.clone());
		peers.retain(|peer| {
			!(peer.well_known_name() == Some(&owned_well_known_name)
				&& peer.unique_name() == name_owner)
		});
	}

	/// Update a `Peer` with a new owner of it's well-known name in the list of peers.
	async fn update_well_known_owner(
		&self,
		well_known_name: &WellKnownName<'_>,
		old_name_owner: &UniqueName<'_>,
		new_name_owner: &UniqueName<'_>,
		conn: &zbus::Connection,
	) -> AtspiResult<()> {
		let socket_address = BusName::from(new_name_owner.clone()).get_p2p_address(conn).await?;
		let p2p_connection = Builder::address(socket_address.clone()).p2p().build().await?;

		let well_known_name = Some(OwnedWellKnownName::from(well_known_name.clone()));
		let old_name_owner = OwnedUniqueName::from(old_name_owner.clone());
		let unique_name = OwnedUniqueName::from(new_name_owner.clone());

		let peer = Peer {
			unique_name,
			well_known_name: well_known_name.clone(),
			socket_address,
			p2p_connection,
		};

		let mut peers = self.peers.lock().expect("lock already held by current thread");
		let Some(existing_peer) = peers.iter_mut().find(|p| {
			p.well_known_name() == well_known_name.as_ref() && p.unique_name() == &old_name_owner
		}) else {
			return Err(AtspiError::Owned(format!(
				"Owner swap failed: {well_known_name:?} with owner {old_name_owner} not found"
			)));
		};

		*existing_peer = peer;
		Ok(())
	}

	/// Updates the list of peers according to a `NameOwnerChanged` signal.
	async fn update_peer_list(
		&self,
		name_owner_event: &zbus::fdo::NameOwnerChanged,
		conn: &zbus::Connection,
	) {
		let Ok(args) = name_owner_event.args() else {
			debug!("Received name owner changed event without args, skipping.");
			return;
		};
		let name = args.name().clone();
		let new = args.new_owner().clone();
		let old = args.old_owner().clone();

		// Whoever owns the name now may offer a P2P connection.
		self.without_p2p
			.lock()
			.expect("lock already held by current thread")
			.remove(&name.to_owned());

		let Some(action) = PeerAction::new(&name, old.as_ref(), new.as_ref()) else {
			debug!("Ignoring `NameOwnerChanged` for {name}: unknown owners ({old:?}, {new:?}).");
			return;
		};

		match action {
			// Application appeared on the bus.
			PeerAction::InsertUnique(unique_name) => {
				match self.insert_unique(&unique_name, conn).await {
					Ok(()) => info!("Inserted unique name: {unique_name} into the peer list."),
					Err(err) => warn!("Failed to insert unique name: {unique_name}: {err}"),
				}
			}

			// Unique name left the bus.
			PeerAction::RemoveUnique(unique_name) => {
				self.remove_unique(&unique_name);
				info!("Removed unique name: {unique_name} from the peer list.");
			}

			// Well-known name appeared on the bus.
			PeerAction::InsertWellKnown { name, owner } => {
				match self.insert_well_known(&name, &owner, conn).await {
					Ok(()) => info!("Inserted {name} ({owner}) into the peer list."),
					Err(err) => warn!("Failed to insert {name} ({owner}): {err}"),
				}
			}

			// Well-known name left the bus.
			PeerAction::RemoveWellKnown { name, owner } => {
				self.remove_well_known(&name, &owner);
				info!("Removed {name} ({owner}) from the peer list.");
			}

			// Well-known name received a new owner on the bus.
			PeerAction::ReplaceOwner { name, old_owner, new_owner } => {
				match self
					.update_well_known_owner(&name, &old_owner, &new_owner, conn)
					.await
				{
					Ok(()) => info!("Updated owner of {name} from {old_owner} to {new_owner}."),
					Err(err) => warn!("Failed to update owner of {name} to {new_owner}: {err}"),
				}
			}
		}
	}

	async fn listener_task(peers: Self, conn: zbus::Connection) {
		let dbus_proxy = match DBusProxy::new(&conn).await {
			Ok(proxy) => proxy,
			Err(err) => {
				error!("Failed to create DBusProxy for peer listener: {err}");
				return;
			}
		};

		let Ok(mut name_owner_changed_stream) =
			dbus_proxy.receive_name_owner_changed().await.inspect_err(|err| {
				debug!("Failed to receive `NameOwnerChanged` stream: {err}");
			})
		else {
			return;
		};

		while let Some(name_owner_event) = name_owner_changed_stream.next().await {
			peers.update_peer_list(&name_owner_event, &conn).await;
		}

		warn!("Peer listener task stopped, clearing peers list.");
		peers.clear();
	}

	/// Spawns a task which listens for peer mutations.
	///
	/// This task listens for `NameOwnerChanged` signals and updates the list of peers accordingly.
	///
	/// # Note
	/// This function is called internally by `AccessibilityConnection::new()`.
	pub(crate) fn spawn_peer_listener_task(&self, conn: &zbus::Connection) {
		let listener = Self::listener_task(self.clone(), conn.clone());

		#[cfg(feature = "tokio")]
		if let Ok(runtime) = tokio::runtime::Handle::try_current() {
			runtime.spawn(listener);
			return;
		}
		zruntime::spawn(listener).detach();
	}

	/// Clears the list of peers.
	///
	/// # Note
	/// This is used to reset the list of peers when the D-Bus connection is lost.
	fn clear(&self) {
		let mut peers = self.peers.lock().expect("lock already held by current thread");
		peers.clear();
	}
}

/// A change to the list of peers, resolved from a `NameOwnerChanged` signal.
#[derive(Debug, PartialEq, Eq)]
enum PeerAction<'a> {
	/// A unique name appeared on the bus.
	InsertUnique(UniqueName<'a>),
	/// A unique name left the bus.
	RemoveUnique(UniqueName<'a>),
	/// A well-known name appeared on the bus.
	InsertWellKnown { name: WellKnownName<'a>, owner: UniqueName<'a> },
	/// A well-known name left the bus.
	RemoveWellKnown { name: WellKnownName<'a>, owner: UniqueName<'a> },
	/// A well-known name received a new owner on the bus.
	ReplaceOwner { name: WellKnownName<'a>, old_owner: UniqueName<'a>, new_owner: UniqueName<'a> },
}

impl<'a> PeerAction<'a> {
	/// Resolves the arguments of a `NameOwnerChanged` signal into a `PeerAction`.
	///
	/// Returns `None` for argument combinations that do not change the list of peers.
	///
	/// `NameOwnerChanged` table (U = Unique, W = Well-Known):
	///
	/// | Name | Old Owner | New Owner | Action            |
	/// |------|-----------|-----------|-------------------|
	/// |   U  |   None    |  Some(U)  | `InsertUnique`    |
	/// |   U  |   Some(U) |    None   | `RemoveUnique`    |
	/// |   W  |   None    |  Some(U)  | `InsertWellKnown` |
	/// |   W  |   Some(U) |    None   | `RemoveWellKnown` |
	/// |   W  |   Some(U) |  Some(U)  | `ReplaceOwner`    |
	fn new(
		name: &BusName<'a>,
		old_owner: Option<&UniqueName<'a>>,
		new_owner: Option<&UniqueName<'a>>,
	) -> Option<Self> {
		match (name, old_owner, new_owner) {
			(BusName::Unique(unique_name), None, Some(new_owner)) => {
				debug_assert_eq!(
					new_owner, unique_name,
					"When a name appears on the bus, the new owner must be the unique name itself."
				);
				Some(Self::InsertUnique(unique_name.clone()))
			}
			(BusName::Unique(unique_name), Some(old_owner), None) => {
				debug_assert_eq!(
					old_owner, unique_name,
					"When a unique name is removed from the bus, the old owner must be the unique name itself."
				);
				Some(Self::RemoveUnique(unique_name.clone()))
			}
			(BusName::WellKnown(name), None, Some(owner)) => {
				Some(Self::InsertWellKnown { name: name.clone(), owner: owner.clone() })
			}
			(BusName::WellKnown(name), Some(owner), None) => {
				Some(Self::RemoveWellKnown { name: name.clone(), owner: owner.clone() })
			}
			(BusName::WellKnown(name), Some(old_owner), Some(new_owner)) => {
				Some(Self::ReplaceOwner {
					name: name.clone(),
					old_owner: old_owner.clone(),
					new_owner: new_owner.clone(),
				})
			}
			// Unknown combination.
			(_, _, _) => None,
		}
	}
}

/// Trait for P2P connection handling.
pub trait P2P {
	/// Returns a P2P connected `AccessibleProxy`for object, _if available_.\
	/// If the application does not support P2P, this returns an `AccessibleProxy` for the object with a bus connection.
	fn object_as_accessible(
		&'_ self,
		obj: &ObjectRefOwned,
	) -> impl std::future::Future<Output = AtspiResult<AccessibleProxy<'_>>>;

	/// Returns a P2P connected `AccessibleProxy` to the root  accessible object for the given bus name, _if available_.\
	/// If the P2P connection is not available, it returns an `AccessibleProxy` with a bus connection.
	fn bus_name_as_root_accessible(
		&'_ self,
		name: &BusName,
	) -> impl std::future::Future<Output = AtspiResult<AccessibleProxy<'_>>>;

	/// Return a list of peers that are currently connected.
	fn peers(&self) -> Arc<Mutex<Vec<Peer>>>;

	/// Returns a [`Peer`] by its bus name.
	fn get_peer(&self, bus_name: &BusName<'_>) -> Option<Peer>;
}

impl P2P for crate::AccessibilityConnection {
	/// Returns a P2P connected `AccessibleProxy` for the object, _if available_.\
	/// If the application does not support P2P, an `AccessibleProxy` with a bus connection is returned.
	///
	/// # Examples
	/// ```rust
	/// # use tokio_test::block_on;
	/// use zbus::names::UniqueName;
	/// use zbus::ObjectPath;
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
	/// If the `AccessibleProxy` cannot be created, or if the object path is invalid.
	///
	/// # Note
	/// This function will first try to find a [`Peer`] with a P2P connection
	async fn object_as_accessible(&self, obj: &ObjectRefOwned) -> AtspiResult<AccessibleProxy<'_>> {
		if obj.is_null() {
			return Err(AtspiError::NullRef(
				"`p2p::object_as_accessible` called with null-reference ObjectRef",
			));
		}

		let name = obj.name().ok_or(AtspiError::MissingName)?.to_owned();
		let name = OwnedUniqueName::from(name);
		let path = obj.path();

		let bus_name = BusName::Unique(name.as_ref());
		let conn = self.peers.connection_or_connect(&bus_name, self.connection()).await;

		// Use p2p-connection or fall-back bus connection.
		let conn = conn.unwrap_or_else(|| self.connection().clone());

		AccessibleProxy::builder(&conn)
			.destination(name)
			.path(path)
			.cache_properties(CacheProperties::No)
			.build()
			.await
			.map_err(Into::into)
	}

	/// Returns a P2P connected [`AccessibleProxy`] to the root accessible object for the given bus name _if available_.\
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
	/// In case of an invalid connection or object path.
	async fn bus_name_as_root_accessible(
		&'_ self,
		name: &BusName<'_>,
	) -> AtspiResult<AccessibleProxy<'_>> {
		// Look up peer by bus name
		let conn = self.peers.connection_or_connect(name, self.connection()).await;

		// Use p2p-connection or fall-back bus connection.
		let conn = conn.unwrap_or_else(|| self.connection().clone());

		AccessibleProxy::builder(&conn)
			.path(ACCESSIBLE_ROOT_PATH)
			.destination(name.to_owned())
			.cache_properties(CacheProperties::No)
			.build()
			.await
			.map_err(Into::into)
	}

	/// Get the currently connected P2P capable peers.
	///
	/// # Examples
	/// ```rust
	/// # use tokio_test::block_on;
	/// use atspi_connection::AccessibilityConnection;
	/// use atspi_connection::{P2P, Peer};
	///
	/// # block_on(async {
	///   let conn = AccessibilityConnection::new().await.unwrap();
	///   let locked_peers = conn.peers();
	///   let peers = locked_peers.lock().expect("lock already held by current thread");
	///   for peer in &*peers {
	///       println!("Peer: {} at {}", peer.unique_name(), peer.socket_address());
	///   }
	/// # });
	/// ```
	fn peers(&self) -> Arc<Mutex<Vec<Peer>>> {
		self.peers.inner()
	}

	/// Returns a [`Peer`] by its bus name.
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
	///   let peer: Option<Peer> = a11y.get_peer(&bus_name);
	/// # });
	/// ```
	fn get_peer(&self, bus_name: &BusName<'_>) -> Option<Peer> {
		self.peers.get_peer(bus_name)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use zbus::{connection::socket::Channel, Guid};

	async fn in_memory_connection() -> zbus::Connection {
		let (channel, _other_end) = Channel::pair();
		Builder::authenticated_socket(channel, Guid::generate())
			.p2p()
			.build()
			.await
			.unwrap()
	}

	fn peer(
		unique_name: &'static str,
		well_known_name: Option<&'static str>,
		conn: &zbus::Connection,
	) -> Peer {
		Peer {
			unique_name: UniqueName::from_static_str_unchecked(unique_name).into(),
			well_known_name: well_known_name
				.map(|name| WellKnownName::from_static_str_unchecked(name).into()),
			socket_address: Address::try_from("unix:path=/tmp/atspi-test").unwrap(),
			p2p_connection: conn.clone(),
		}
	}

	#[test]
	fn remove_well_known_only_removes_that_peer() {
		tokio_test::block_on(async {
			let conn = in_memory_connection().await;
			let peers = Peers {
				peers: Arc::new(Mutex::new(vec![
					peer(":1.1", None, &conn),
					peer(":1.2", Some("org.example.Leaving"), &conn),
					peer(":1.3", Some("org.example.Staying"), &conn),
				])),
				..Peers::default()
			};

			peers.remove_well_known(
				&WellKnownName::from_static_str_unchecked("org.example.Leaving"),
				&UniqueName::from_static_str_unchecked(":1.2"),
			);

			let remaining: Vec<String> = peers
				.peers
				.lock()
				.unwrap()
				.iter()
				.map(|peer| peer.unique_name().to_string())
				.collect();
			assert_eq!(remaining, [":1.1", ":1.3"]);
		});
	}

	async fn a11y_bus_address() -> Address {
		let session = zbus::Connection::session().await.unwrap();
		let bus_proxy = atspi_proxies::bus::BusProxy::new(&session).await.unwrap();
		bus_proxy.get_address().await.unwrap().parse().unwrap()
	}

	#[test]
	fn silent_application_times_out() {
		tokio_test::block_on(async {
			let address = a11y_bus_address().await;
			let bus = Builder::address(address.clone()).build().await.unwrap();
			// A connection without an object server never answers a method call.
			let silent = Builder::address(address).build().await.unwrap();
			let name = BusName::from(silent.unique_name().unwrap().clone());

			let Err(AtspiError::IO(err)) = Peer::try_from_bus_name(name, &bus).await else {
				panic!("a silent application must not become a peer");
			};
			assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
		});
	}

	#[test]
	fn silent_socket_times_out() {
		tokio_test::block_on(async {
			let bus = Builder::address(a11y_bus_address().await).build().await.unwrap();
			let name = BusName::from(bus.unique_name().unwrap().clone());
			let path = std::env::temp_dir().join(format!("atspi-silent-{}", std::process::id()));
			// Takes connections into its backlog and never answers the handshake.
			let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
			let address = format!("unix:path={}", path.display());

			let peer = Peer::try_new(name, address.as_str(), &bus).await;
			std::fs::remove_file(&path).unwrap();

			let Err(AtspiError::IO(err)) = peer else {
				panic!("a silent socket must not become a peer");
			};
			assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
		});
	}

	/// An application that offers a P2P connection at the address it holds.
	struct Application(String);

	#[zbus::interface(name = "org.a11y.atspi.Application")]
	impl Application {
		fn get_application_bus_address(&self) -> &str {
			&self.0
		}
	}

	/// Joins the accessibility bus as an application that offers a P2P connection.
	///
	/// Returns its bus connection, and the thread that accepts the given number of
	/// P2P connections.
	async fn p2p_application(
		bus_address: Address,
		p2p_connections: usize,
	) -> (zbus::Connection, std::thread::JoinHandle<Vec<zbus::Connection>>) {
		let path = std::env::temp_dir().join(format!("atspi-test-{}", Guid::generate()));
		let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let application = Builder::address(bus_address)
			.serve_at(ACCESSIBLE_ROOT_PATH, Application(format!("unix:path={}", path.display())))
			.build()
			.await
			.unwrap();

		let p2p_server = std::thread::spawn(move || {
			let accept = |stream: std::io::Result<_>| {
				let server = Builder::unix_stream(stream.unwrap()).server(Guid::generate()).p2p();
				zruntime::block_on(server.build()).unwrap()
			};
			let connections = listener.incoming().take(p2p_connections).map(accept).collect();
			std::fs::remove_file(path).unwrap();
			connections
		});
		(application, p2p_server)
	}

	#[test]
	fn first_lookup_connects_to_peer() {
		tokio_test::block_on(async {
			let bus_address = a11y_bus_address().await;
			let (application, p2p_server) = p2p_application(bus_address.clone(), 1).await;
			let name = application.unique_name().unwrap().clone();
			let bus = Builder::address(bus_address).build().await.unwrap();
			let peers = Peers::default();

			let connection = peers.connection_or_connect(&BusName::from(name.clone()), &bus).await;

			assert!(connection.is_some());
			let peers = peers.peers.lock().unwrap();
			assert_eq!(peers.len(), 1);
			assert_eq!(peers[0].unique_name(), &name);
			let _p2p_connections = p2p_server.join().unwrap();
		});
	}

	#[test]
	fn concurrent_lookups_add_peer_once() {
		tokio_test::block_on(async {
			let bus_address = a11y_bus_address().await;
			let (application, p2p_server) = p2p_application(bus_address.clone(), 2).await;
			let name = BusName::from(application.unique_name().unwrap().clone());
			let bus = Builder::address(bus_address).build().await.unwrap();
			let peers = Peers::default();

			let (first, second) =
				futures_lite::future::zip(peers.connect(&name, &bus), peers.connect(&name, &bus))
					.await;

			assert!(first.is_some() && second.is_some());
			assert_eq!(peers.peers.lock().unwrap().len(), 1);
			let _p2p_connections = p2p_server.join().unwrap();
		});
	}

	#[test]
	fn name_without_p2p_is_asked_once() {
		tokio_test::block_on(async {
			let address = a11y_bus_address().await;
			let bus = Builder::address(address.clone()).build().await.unwrap();
			// A connection without an object server never answers a method call.
			let silent = Builder::address(address).build().await.unwrap();
			let name = BusName::from(silent.unique_name().unwrap().clone());
			let peers = Peers::default();

			assert!(peers.connect(&name, &bus).await.is_none());
			let second_lookup = std::time::Instant::now();
			assert!(peers.connect(&name, &bus).await.is_none());

			assert!(second_lookup.elapsed() < PEER_TIMEOUT);
		});
	}

	#[test]
	fn name_without_owner_is_not_remembered() {
		tokio_test::block_on(async {
			let bus = Builder::address(a11y_bus_address().await).build().await.unwrap();
			let peers = Peers::default();

			// No `NameOwnerChanged` will follow for a name that has left the bus already.
			let gone = BusName::from(unique(":1.4294967295"));
			assert!(peers.connect(&gone, &bus).await.is_none());

			assert!(peers.without_p2p.lock().unwrap().is_empty());
		});
	}

	/// A `NameOwnerChanged` signal, where an empty owner stands for no owner.
	fn name_owner_changed(
		name: &str,
		old_owner: &str,
		new_owner: &str,
	) -> zbus::fdo::NameOwnerChanged {
		let signal = zbus::Message::signal(
			"/org/freedesktop/DBus",
			"org.freedesktop.DBus",
			"NameOwnerChanged",
		)
		.build(&(name, old_owner, new_owner))
		.unwrap();
		zbus::fdo::NameOwnerChanged::from_message(signal).unwrap()
	}

	#[test]
	fn owner_change_forgets_name_without_p2p() {
		tokio_test::block_on(async {
			let conn = in_memory_connection().await;
			let peers = Peers::default();
			let name = BusName::from(unique(":1.1"));
			peers.without_p2p.lock().unwrap().insert(name);

			let signal = name_owner_changed(":1.1", ":1.1", "");
			peers.update_peer_list(&signal, &conn).await;

			assert!(peers.without_p2p.lock().unwrap().is_empty());
		});
	}

	fn unique(name: &'static str) -> UniqueName<'static> {
		UniqueName::from_static_str_unchecked(name)
	}

	fn well_known(name: &'static str) -> WellKnownName<'static> {
		WellKnownName::from_static_str_unchecked(name)
	}

	#[test]
	fn unique_name_appearing_inserts_unique() {
		let name = BusName::from(unique(":1.1"));
		let action = PeerAction::new(&name, None, Some(&unique(":1.1")));
		assert_eq!(action, Some(PeerAction::InsertUnique(unique(":1.1"))));
	}

	#[test]
	fn unique_name_leaving_removes_unique() {
		let name = BusName::from(unique(":1.1"));
		let action = PeerAction::new(&name, Some(&unique(":1.1")), None);
		assert_eq!(action, Some(PeerAction::RemoveUnique(unique(":1.1"))));
	}

	#[test]
	fn unique_name_without_owners_is_no_action() {
		let name = BusName::from(unique(":1.1"));
		assert_eq!(PeerAction::new(&name, None, None), None);
	}

	#[test]
	fn unique_name_changing_owner_is_no_action() {
		let name = BusName::from(unique(":1.1"));
		let action = PeerAction::new(&name, Some(&unique(":1.1")), Some(&unique(":1.2")));
		assert_eq!(action, None);
	}

	#[test]
	fn well_known_name_appearing_inserts_well_known() {
		let name = BusName::from(well_known("org.example.App"));
		let action = PeerAction::new(&name, None, Some(&unique(":1.1")));
		assert_eq!(
			action,
			Some(PeerAction::InsertWellKnown {
				name: well_known("org.example.App"),
				owner: unique(":1.1"),
			})
		);
	}

	#[test]
	fn well_known_name_leaving_removes_well_known() {
		let name = BusName::from(well_known("org.example.App"));
		let action = PeerAction::new(&name, Some(&unique(":1.1")), None);
		assert_eq!(
			action,
			Some(PeerAction::RemoveWellKnown {
				name: well_known("org.example.App"),
				owner: unique(":1.1"),
			})
		);
	}

	#[test]
	fn well_known_name_changing_owner_replaces_owner() {
		let name = BusName::from(well_known("org.example.App"));
		let action = PeerAction::new(&name, Some(&unique(":1.1")), Some(&unique(":1.2")));
		assert_eq!(
			action,
			Some(PeerAction::ReplaceOwner {
				name: well_known("org.example.App"),
				old_owner: unique(":1.1"),
				new_owner: unique(":1.2"),
			})
		);
	}

	#[test]
	fn well_known_name_without_owners_is_no_action() {
		let name = BusName::from(well_known("org.example.App"));
		assert_eq!(PeerAction::new(&name, None, None), None);
	}
}
