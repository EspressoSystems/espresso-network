// Copyright (c) 2022 Espresso Systems (espressosys.com)
// This file is part of the HotShot Query Service library.
//
// This program is free software: you can redistribute it and/or modify it under the terms of the GNU
// General Public License as published by the Free Software Foundation, either version 3 of the
// License, or (at your option) any later version.
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without
// even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
// General Public License for more details.
// You should have received a copy of the GNU General Public License along with this program. If not,
// see <https://www.gnu.org/licenses/>.

use hotshot_types::traits::node_implementation::NodeType;

use super::{self as sql, Error, SqlStorage};
use crate::{
    Header, Payload,
    availability::{QueryableHeader, QueryablePayload},
    data_source::{
        AvailabilityProvider, FetchingDataSource, fetching, storage::StorageConnectionType,
    },
};

pub type Builder<Types, Provider> = fetching::Builder<Types, SqlStorage, Provider>;

pub type Config = sql::Config;

impl Config {
    /// Connect to the database with this config.
    pub async fn connect<Types, P: AvailabilityProvider<Types>>(
        self,
        provider: P,
    ) -> Result<SqlDataSource<Types, P>, Error>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        self.builder(provider).await?.build().await
    }

    /// Connect to the database, setting options on the underlying [`FetchingDataSource`] using the
    /// [`fetching::Builder`] interface.
    pub async fn builder<Types, P: AvailabilityProvider<Types>>(
        self,
        provider: P,
    ) -> Result<Builder<Types, P>, Error>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        SqlDataSource::connect(self, provider).await
    }
}

/// A data source for the APIs provided in this crate, backed by a SQL database.
///
/// # Administration
///
/// This data source will automatically connect to and perform queries on a remote SQL database.
/// However, _administration_ of the database, such as initialization, resetting, and backups, is
/// left out of the scope of this implementation, and is expected to be performed manually using
/// off-the-shelf DBMS administration tools. The one exception is migrations, which are handled
/// transparently by the [`SqlDataSource`].
///
/// ## Schema
///
/// All the objects created and used by [`SqlDataSource`] are grouped under a schema for easy
/// management. By default, the schema is named `hotshot`, and is created the first time a
/// [`SqlDataSource`] is constructed. On Postgres, the name of the schema can be configured by
/// setting [`Config::schema`](crate::data_source::sql::postgres::Config::schema).
///
/// ## Initialization
///
/// When creating a PostgreSQL [`SqlDataSource`], the caller can use [`Config`] to specify the host, user, and
/// database for the connection. For SQLite, the caller instead specifies the file path of the
/// database.
/// As such, [`SqlDataSource`] is not very opinionated about how the
/// database instance is set up. The administrator must simply ensure that there is a database
/// dedicated to the [`SqlDataSource`] and a user with appropriate permissions (all on `SCHEMA` and
/// all on `DATABASE`) over that database.
///
/// Here is an example of how a sufficient database could be initialized. When using the standard
/// `postgres` Docker image, these statements could be placed in
/// `/docker-entrypoint-initdb.d/init.sql` to automatically initialize the database upon startup.
///
/// ```sql
/// CREATE DATABASE hotshot_query_service;
/// \connect hotshot_query_service;
/// CREATE USER hotshot_user WITH PASSWORD 'password';
/// GRANT ALL ON SCHEMA public TO hotshot_user;
/// GRANT ALL ON DATABASE hotshot_query_service TO hotshot_user WITH GRANT OPTION;
/// ```
///
/// For SQLite, simply provide the file path, and the file will be created if it does not already exist.
///
/// One could then connect to this database with the following [`Config`] for postgres:
///
/// ```
/// # use hotshot_query_service::data_source::sql::postgres::Config;
/// Config::default()
///     .host("postgres.database.hostname")
///     .database("hotshot_query_service")
///     .user("hotshot_user")
///     .password("password")
/// # ;
/// ```
/// Or configure it as follows for SQLite:
///
/// ```
/// # use hotshot_query_service::data_source::sql::sqlite::Config;
/// Config::default()
///     .db_path("temp.db".into())
/// # ;
/// ```
/// ## Resetting
///
/// In general, resetting the database when necessary is left up to the administrator. However, for
/// convenience, we do provide a [`reset_schema`](Config::reset_schema) option which can be used to
/// wipe out existing state and create a fresh instance of the query service. This is particularly
/// useful for development and staging environments. This function will permanently delete all
/// tables associated with the schema used by this query service, but will not reset other schemas
/// or database.
///
/// ## Migrations
///
/// For the [`SqlDataSource`] to work, the database must be initialized with the appropriate schema,
/// and the schema must be kept up to date when deploying a new version of this software which
/// depends on a different schema. Both of these tasks are accomplished via _migrations_.
///
/// Each release of this software is bundled with a sequence of migration files: one migration for
/// each release that changed the schema, including the latest one. Replaying these SQL files
/// against a database with an older version of the schema, including a completely empty database,
/// will bring it up to date with the schema required by this version of the software. Upon creating
/// an instance of [`SqlDataSource`] and connecting to a database, the data source will
/// automatically fetch the current version from the database and, if it is old, replay the
/// necessary migration files.
///
/// ## Custom Migrations
///
/// In keeping with the philosophy of this crate, [`SqlDataSource`] is designed to be
/// [extensible and composable](#extension-and-composition). When extending the provided APIs with
/// new, application-specific queries, it will often be desirable to alter the schema of the
/// database in some way, such as adding additional columns to some of the tables or creating new
/// indices. When composing the provided APIs with additional API modules, it may also be desirable
/// to alter the schema, although the changes are more likely to be completely independent of the
/// schema used by this data source, such as adding entirely new tables.
///
/// In either case, the default schema can be modified by inserting additional migrations between
/// the migrations distributed with this crate. The new migrations will then automatically be
/// replayed as necessary when initializing a [`SqlDataSource`]. New custom migrations can be
/// added with each software update, to keep the custom data up to date as the default schema
/// changes.
///
/// Custom migrations can be inserted using [`Config::migrations`]. Each custom migration will be
/// inserted into the overall sequence of migrations in order of version number. The migrations
/// provided by this crate only use version numbers which are multiples of 100, so the non-multiples
/// can be used to insert custom migrations between the default migrations. You can also replace a
/// default migration completely by providing a custom migration with the same version number. This
/// may be useful when an earlier custom migration has altered the schema in such a way that a later
/// migration no longer works as-is. However, this technique is error prone and should be used only
/// when necessary.
///
/// When using custom migrations, it is the user's responsibility to ensure that the resulting
/// schema is compatible with the schema expected by [`SqlDataSource`]. Adding things (tables,
/// columns, indices) should usually be safe. Removing, altering, or renaming things should be done
/// with extreme caution.
///
/// It is standard to store custom migrations as SQL files in a sub-directory of the crate. For ease
/// of release and deployment, such directories can be embedded into a Rust binary and parsed into
/// a list of [`Migration`](sql::Migration) objects using the
/// [`include_migrations`](crate::include_migrations) macro.
///
/// It is also possible to take complete control over migrating the schema using
/// [`Config::no_migrations`] to prevent the [`SqlDataSource`] from running its own migrations. The
/// database administrator then becomes responsible for manually migrating the database, ensuring the
/// schema is up to date, and ensuring that the schema is at all times compatible with the schema
/// expected by the current version of this software. Nevertheless, this may be the best option when
/// your application-specific schema has diverged significantly from the default schema.
///
/// # Synchronization
///
/// [`SqlDataSource`] implements [`VersionedDataSource`](crate::data_source::VersionedDataSource),
/// which means changes are applied to the underlying database via transactions. [`Transaction`]
/// maps exactly to a transaction in the underling RDBMS, and inherits the underlying concurrency
/// semantics.
///
/// [`Transaction`]: sql::Transaction
///
/// # Extension and Composition
///
/// [`SqlDataSource`] is designed to be both extensible (so you can add additional state to the API
/// modules defined in this crate) and composable (so you can use [`SqlDataSource`] as one component
/// of a larger state type for an application with additional modules).
///
/// ## Extension
///
/// It is possible to add additional, application-specific state to [`SqlDataSource`]. If the new
/// state should live in memory, simply wrap the [`SqlDataSource`] in an
/// [`ExtensibleDataSource`](crate::data_source::ExtensibleDataSource):
///
/// ```
/// # use hotshot_query_service::data_source::{
/// #   sql::{Error, postgres::{Config, SqlDataSource}}, ExtensibleDataSource,
/// # };
/// # use hotshot_query_service::fetching::provider::NoFetching;
/// # use hotshot_query_service::testing::mocks::MockTypes as AppTypes;
/// # async fn doc(config: Config) -> Result<(), Error> {
/// type AppState = &'static str;
///
/// let data_source: ExtensibleDataSource<SqlDataSource<AppTypes, NoFetching>, AppState> =
///     ExtensibleDataSource::new(config.connect(NoFetching).await?, "app state");
/// # Ok(())
/// # }
/// ```
///
/// The [`ExtensibleDataSource`](crate::data_source::ExtensibleDataSource) wrapper implements all
/// the same data source traits as [`SqlDataSource`], and also provides access to the `AppState`
/// parameter for use in API endpoint handlers. This can be used to implement an app-specific data
/// source trait and add a new API endpoint that uses this app-specific data, as described in the
/// [extension guide](crate#extension).
///
/// If the new application-specific state should live in the SQL database itself, the implementation
/// is more involved, but still possible. Follow the steps for [custom
/// migrations](#custom-migrations) to modify the database schema to account for the new data you
/// want to store. You can then access this data through the [`SqlDataSource`] using
/// [`read`](crate::data_source::VersionedDataSource::read) to run a custom read-only SQL query or
/// [`write`](crate::data_source::VersionedDataSource::write) to execute a custom atomic mutation of
/// the database.
///
/// ## Composition
///
/// Composing [`SqlDataSource`] with other module states is fairly simple -- just
/// create an aggregate struct containing both [`SqlDataSource`] and your additional module
/// states, as described in the [composition guide](crate#composition). If the additional modules
/// have data that should live in the same database as the [`SqlDataSource`] data, you can follow
/// the steps in [custom migrations](#custom-migrations) to accommodate this.
///
/// ```
/// # use futures::{Stream, StreamExt};
/// # use hotshot_query_service::data_source::{
/// #   sql::postgres::{Config, SqlDataSource}, Transaction, UpdateDataSource, VersionedDataSource,
/// # };
/// # use hotshot_query_service::fetching::provider::NoFetching;
/// # use hotshot_query_service::testing::mocks::MockTypes as AppTypes;
/// # use hotshot_types::new_protocol::CoordinatorEvent;
/// # use std::sync::Arc;
/// # use tokio::spawn;
/// struct AppState {
///     hotshot_qs: SqlDataSource<AppTypes, NoFetching>,
///     // additional state for other modules
/// }
///
/// async fn init_state(
///     config: Config,
///     mut events: impl Stream<Item = CoordinatorEvent<AppTypes>> + Send + Unpin + 'static,
/// ) -> anyhow::Result<Arc<AppState>> {
///     let mut hotshot_qs = config.connect(NoFetching).await?;
///     // Initialize storage for other modules, using `hotshot_qs` to access the database.
///     let tx = hotshot_qs.write().await?;
///     // ...
///     tx.commit().await?;
///
///     let state = Arc::new(AppState {
///         hotshot_qs,
///         // additional state for other modules
///     });
///
///     spawn({
///         let state = state.clone();
///         async move {
///             while let Some(event) = events.next().await {
///                 if state.hotshot_qs.update(&event).await.is_err() {
///                     continue;
///                 }
///
///                 let mut tx = state.hotshot_qs.write().await.unwrap();
///                 // Update other modules' states based on `event`, using `tx` to access the
///                 // database.
///                 tx.commit().await.unwrap();
///             }
///         }
///     });
///
///     Ok(state)
/// }
/// ```
pub type SqlDataSource<Types, P> = FetchingDataSource<Types, SqlStorage, P>;

impl<Types, P: AvailabilityProvider<Types>> SqlDataSource<Types, P>
where
    Types: NodeType,
    Header<Types>: QueryableHeader<Types>,
    Payload<Types>: QueryablePayload<Types>,
{
    /// Connect to a remote database.
    ///
    /// This function returns a [`fetching::Builder`] which can be used to set options on the
    /// underlying [`FetchingDataSource`], before constructing the [`SqlDataSource`] with
    /// [`build`](fetching::Builder::build). For a convenient constructor that uses the default
    /// fetching options, see [`Config::connect`].
    pub async fn connect(config: Config, provider: P) -> Result<Builder<Types, P>, Error> {
        Ok(Self::builder(
            SqlStorage::connect(config, StorageConnectionType::Query).await?,
            provider,
        ))
    }
}

// These tests run the `postgres` Docker image, which doesn't work on Windows.
#[cfg(all(any(test, feature = "testing"), not(target_os = "windows")))]
pub mod testing {
    use async_trait::async_trait;
    use hotshot_types::new_protocol::CoordinatorEvent;

    pub use super::sql::testing::TmpDb;
    use super::*;
    use crate::{
        data_source::UpdateDataSource,
        testing::{consensus::DataSourceLifeCycle, mocks::MockTypes},
    };

    #[async_trait]
    impl<P: AvailabilityProvider<MockTypes> + Default> DataSourceLifeCycle
        for SqlDataSource<MockTypes, P>
    {
        type Storage = TmpDb;
        type S = SqlStorage;
        type P = P;

        async fn create(_node_id: usize) -> Self::Storage {
            TmpDb::init().await
        }

        async fn build(
            tmp_db: &Self::Storage,
            opt: impl Send + FnOnce(Builder<MockTypes, P>) -> Builder<MockTypes, P>,
        ) -> Self {
            opt(tmp_db.config().builder(Default::default()).await.unwrap())
                .build()
                .await
                .unwrap()
        }

        async fn reset(tmp_db: &Self::Storage) -> Self {
            tmp_db
                .config()
                .reset_schema()
                .connect(Default::default())
                .await
                .unwrap()
        }

        async fn handle_event(&self, event: &CoordinatorEvent<MockTypes>) {
            self.update(event).await.unwrap();
        }
    }
}

// These tests run the `postgres` Docker image, which doesn't work on Windows.
#[cfg(all(test, not(target_os = "windows")))]
mod generic_test {
    use super::SqlDataSource;
    // For some reason this is the only way to import the macro defined in another module of this
    // crate.
    use crate::*;
    use crate::{fetching::provider::NoFetching, testing::mocks::MockTypes};

    instantiate_data_source_tests!(SqlDataSource<MockTypes, NoFetching>);
}

#[cfg(all(test, not(target_os = "windows")))]
mod test {
    use futures::StreamExt;
    use hotshot_example_types::{
        node_types::TEST_VERSIONS,
        state_types::{TestInstanceState, TestValidatedState},
    };
    use hotshot_types::new_protocol::CoordinatorEvent;

    use super::*;
    use crate::{
        availability::{
            AvailabilityDataSource, BlockInfo, BlockQueryData, LeafQueryData,
            UpdateAvailabilityData, VidCommonQueryData,
        },
        data_source::{
            Transaction, VersionedDataSource,
            storage::{NodeStorage, UpdateAvailabilityStorage},
        },
        fetching::provider::NoFetching,
        testing::{
            chain::{EPOCH_HEIGHT, MockChain, NUM_NODES, genesis_vid},
            consensus::DataSourceLifeCycle,
            mocks::MockTypes,
        },
    };

    type D = SqlDataSource<MockTypes, NoFetching>;

    // This function should be generic, but the file system data source does not currently support
    // storing VID common and later the corresponding share.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_vid_monotonicity() {
        let storage = D::create(0).await;
        let ds = <D as DataSourceLifeCycle>::connect(&storage).await;

        // Insert test data with VID common but no share.
        let leaf = LeafQueryData::<MockTypes>::genesis(
            &TestValidatedState::default(),
            &TestInstanceState::default(),
            TEST_VERSIONS.test,
        )
        .await;
        let (common, shares) = genesis_vid(leaf.header());
        let common = VidCommonQueryData::new(leaf.header().clone(), common);
        ds.append(BlockInfo::new(leaf, None, Some(common.clone()), None))
            .await
            .unwrap();

        assert_eq!(ds.get_vid_common(0).await.await, common);
        NodeStorage::<MockTypes>::vid_share(&mut ds.read().await.unwrap(), 0)
            .await
            .unwrap_err();

        // Re-insert the common data with the share.
        let share0 = shares[0].clone();
        let mut tx = ds.write().await.unwrap();
        tx.insert_vid(&common, Some(&share0)).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(ds.get_vid_common(0).await.await, common);
        assert_eq!(
            NodeStorage::<MockTypes>::vid_share(&mut ds.read().await.unwrap(), 0)
                .await
                .unwrap(),
            share0
        );
    }

    // This function should be generic, but the file system data source does not currently support
    // storing a cert2 below the highest one it holds.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_late_cert2() {
        let storage = D::create(0).await;
        let ds = <D as DataSourceLifeCycle>::connect(&storage).await;
        let mut chain = MockChain::new(NUM_NODES, EPOCH_HEIGHT).await;
        chain.push_empty(4).await;
        let cert2 = |height: usize| chain.cert2(&chain.blocks()[height]).unwrap();
        let late = |cert2| CoordinatorEvent::LateCertificate2 { cert2 };

        // Heights 1 and 2 are decided together, so the decide's cert2 finalizes only height 2.
        ds.handle_event(&chain.decide_event(0..=0, 0)).await;
        ds.handle_event(&chain.decide_event(1..=2, 0)).await;
        assert!(ds.get_cert2(1).await.try_resolve().is_err());
        assert_eq!(ds.get_cert2(2).await.await, cert2(2));

        // A cert2 naming a leaf other than the one decided at its height is discarded.
        let mut forked = cert2(1);
        forked.data.leaf_commit = chain.blocks()[2].leaf.hash();
        ds.handle_event(&late(forked)).await;
        assert!(ds.get_cert2(1).await.try_resolve().is_err());

        // The cert2 naming the decided leaf is stored.
        ds.handle_event(&late(cert2(1))).await;
        assert_eq!(ds.get_cert2(1).await.await, cert2(1));

        // A stored cert2 is kept when another one over the same leaf arrives, as a re-vote's
        // would at a later view.
        let mut revote = cert2(1);
        revote.view_number += 1;
        ds.handle_event(&late(revote)).await;
        assert_eq!(ds.get_cert2(1).await.await, cert2(1));

        // A cert2 arriving before its leaf has been ingested is dropped, not held; it can be
        // stored once the leaf is available.
        ds.handle_event(&late(cert2(3))).await;
        ds.handle_event(&chain.decide_event(3..=4, 0)).await;
        assert!(ds.get_cert2(3).await.try_resolve().is_err());
        ds.handle_event(&late(cert2(3))).await;
        assert_eq!(ds.get_cert2(3).await.await, cert2(3));
    }

    /// Test subscription streams for identical payloads.
    ///
    /// The specific case that may be problematic is this:
    /// * We get a `Decide` which is missing the payload and/or VID common
    /// * _But_ we already have a block with an identical payload/VID common
    /// * We call `store_and_notify` without the payload/VID common, meaning existing subscription
    ///   streams will not get notified
    /// * We call `Fetcher::get` got fetch the missing data, but because we already have data in the
    ///   database that satisfies, the request, we do not spawn a fetch and notify
    ///
    /// This specifically affects subscription streams which are following the chain head. In all
    /// other cases, we would try explicitly loading the next object in the stream from the database
    /// before passively waiting for it, and this would succeed. Only in the case of a stream
    /// following the head, do we rely on a passive notification without a corresponding explicit
    /// fetch, even though the explicit fetch would have actually succeeded.
    #[tokio::test]
    #[test_log::test]
    async fn test_subscribe_identical_payload() {
        let storage = D::create(0).await;
        let ds = <D as DataSourceLifeCycle>::connect(&storage).await;

        let mut blocks = ds.subscribe_blocks(0).await;
        let mut vid = ds.subscribe_vid_common(0).await;

        // Send a decide event with all relevant data.
        let mut leaf =
            LeafQueryData::genesis(&Default::default(), &Default::default(), TEST_VERSIONS.test)
                .await;
        let block = BlockQueryData::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        let common = VidCommonQueryData::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        tracing::info!("first decide");
        ds.append(BlockInfo::new(
            leaf.clone(),
            Some(block.clone()),
            Some(common.clone()),
            None,
        ))
        .await
        .unwrap();

        tracing::info!("waiting for first block and VID");
        assert_eq!(blocks.next().await.unwrap(), block);
        assert_eq!(vid.next().await.unwrap(), common);

        // Send a decide event with only the next leaf.
        leaf.leaf.block_header_mut().block_number += 1;
        tracing::info!("second decide");
        ds.append(leaf.clone().into()).await.unwrap();

        tracing::info!("waiting for second block and VID");
        assert_eq!(
            blocks.next().await.unwrap(),
            BlockQueryData::new(leaf.header().clone(), block.payload)
        );
        assert_eq!(
            vid.next().await.unwrap(),
            VidCommonQueryData::new(leaf.header().clone(), common.common)
        );
    }
}
