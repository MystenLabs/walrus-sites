// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, Once},
    time::Duration,
};

use anyhow::{anyhow, bail, Context};
use futures::TryStreamExt;
use move_core_types::{account_address::AccountAddress, language_storage::StructTag};
use move_package::schema::Environment;
use serde::Deserialize;
use site_builder::{
    args::GeneralArgs,
    config::Config as SitesConfig,
    contracts,
    contracts::AssociatedContractStruct,
    types::{Redirects, ResourceDynamicField, Routes, SiteFields, SuiDynamicField, SuiResource},
};
use sui_move_build::BuildConfig;
use sui_sdk::{
    sui_rpc::{
        field::{FieldMask, FieldMaskUtil},
        proto::sui::rpc::v2::{
            changed_object::{IdOperation, InputObjectState, OutputObjectState},
            filter::transaction::move_call,
            ChangedObject,
            ExecutedTransaction,
            GetObjectRequest,
            GetServiceInfoRequest,
            ListTransactionsRequest,
            TransactionFilter,
        },
        Client as GrpcClient,
    },
    SUI_COIN_TYPE,
};
use sui_types::{
    base_types::{ObjectID, SuiAddress},
    dynamic_field::derive_dynamic_field_id,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::TransactionData,
    Identifier,
    TypeTag,
};
use tempfile::TempDir;
use tokio::sync::Mutex as TokioMutex;
use walrus_sdk::{
    core::{
        encoding::{quilt_encoding::QuiltStoreBlob, Primary},
        metadata::QuiltMetadata,
        BlobId,
        QuiltPatchId,
    },
    core_utils::backoff::ExponentialBackoffConfig,
    error::ClientResult,
    node_client::WalrusNodeClient,
    sui::{
        client::{contract_config::ContractConfig, SuiContractClient},
        test_utils::{
            new_wallet_on_sui_test_cluster,
            system_setup::SystemContext,
            TestClusterHandle,
        },
        wallet::Wallet,
    },
};
use walrus_service::test_utils::{test_cluster, StorageNodeHandle, TestCluster};
use walrus_sui::{
    client::{
        retry_client::{retriable_sui_client::MAX_GAS_PAYMENT_OBJECTS, RetriableSuiClient},
        SuiClientError,
    },
    types::transaction::{ObjectChangeEntry, TransactionEffectsStatus},
};
use walrus_test_utils::WithTempDir;

pub mod args_builder;

// ===== Type definitions for blob epoch testing =====

/// Sui object for storage resources (copied from walrus::output module).
#[derive(Debug, PartialEq, Eq, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestStorageResource {
    /// Object ID of the Sui object.
    pub id: ObjectID,
    /// The start epoch of the resource (inclusive).
    pub start_epoch: u32,
    /// The end epoch of the resource (exclusive).
    pub end_epoch: u32,
    /// The total amount of reserved storage.
    pub storage_size: u64,
}

/// Sui object for a blob (copied from walrus::output::SuiBlob).
#[derive(Debug, PartialEq, Eq, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestBlob {
    /// Object ID of the Sui object.
    pub id: ObjectID,
    /// The epoch in which the blob has been registered.
    pub registered_epoch: u32,
    /// The blob ID.
    pub blob_id: walrus_sdk::core::BlobId,
    /// The (unencoded) size of the blob.
    pub size: u64,
    /// The encoding coding type used for the blob.
    pub encoding_type: u8,
    /// The epoch in which the blob was first certified, `None` if the blob is uncertified.
    pub certified_epoch: Option<u32>,
    /// The [`TestStorageResource`] used to store the blob.
    pub storage: TestStorageResource,
    /// Marks the blob as deletable.
    pub deletable: bool,
}

impl AssociatedContractStruct for TestBlob {
    const CONTRACT_STRUCT: contracts::StructTag<'static> = contracts::walrus::Blob;
}

pub struct WalrusSitesClusterState {
    pub walrus_admin_client: WithTempDir<WalrusNodeClient<SuiContractClient>>,
    pub sui_cluster_handle: Arc<TokioMutex<TestClusterHandle>>,
    pub system_context: SystemContext,
    pub walrus_cluster: TestCluster<StorageNodeHandle>,
    pub walrus_sites_publisher: WithTempDir<Wallet>,
}

pub struct TestSetup {
    pub cluster_state: WalrusSitesClusterState,
    pub client: RetriableSuiClient,
    /// Raw gRPC client, for the calls that `RetriableSuiClient` does not offer: searching
    /// transactions by Move call, and reading at a given checkpoint.
    grpc_client: GrpcClient,
    pub sites_config: WithTempDir<(SitesConfig, PathBuf)>,
    pub wallet: WithTempDir<Wallet>,
    pub walrus_config: WithTempDir<(ContractConfig, PathBuf)>,
    pub walrus_sites_package_id: ObjectID,
}

/// Guards the one-time initialization of the RocksDB metrics used by the Walrus test cluster.
static DB_METRICS_INIT: Once = Once::new();

impl TestSetup {
    /// Start test cluster with optional custom epoch duration.
    /// If None, uses the default epoch duration from E2eTestSetupBuilder.
    pub async fn start_local_test_cluster(
        epoch_duration: Option<std::time::Duration>,
    ) -> anyhow::Result<Self> {
        // `typed_store::metrics::DBMetrics::get` lazily initializes the metrics against the global
        // Prometheus registry when nothing has initialized them yet. Several tests in one binary
        // start clusters concurrently, so two of them can race that first initialization and the
        // loser panics with `AlreadyReg`. Initialize once, race-free, with a private registry.
        DB_METRICS_INIT.call_once(|| {
            typed_store::metrics::DBMetrics::init(&prometheus::Registry::new());
        });

        let mut builder = test_cluster::E2eTestSetupBuilder::new();
        if let Some(duration) = epoch_duration {
            builder = builder.with_epoch_duration(duration);
        }
        let (sui_cluster_handle, walrus_cluster, walrus_admin_client, system_context, _) =
            builder.build().await?;
        let rpc_url = sui_cluster_handle.as_ref().lock().await.rpc_url();
        let sui_client =
            RetriableSuiClient::new_for_rpc_urls(&[&rpc_url], ExponentialBackoffConfig::default())?;
        let grpc_client = GrpcClient::new(rpc_url)?;

        // ================================= Publish Walrus-Sites ==================================
        let mut walrus_sites_publisher =
            new_wallet_on_sui_test_cluster(sui_cluster_handle.clone()).await?;
        let walrus_sites_package_id =
            publish_walrus_sites(&sui_client, &mut walrus_sites_publisher.inner).await?;

        // ================================= Create walrus config ==================================
        let walrus_sui_client = walrus_admin_client.inner.sui_client();
        let walrus_config = create_walrus_config(walrus_sui_client)?;

        // ========================== Create new wallet and sites config ===========================
        let test_wallet =
            new_wallet_with_sui_and_wal(sui_cluster_handle.clone(), walrus_sui_client).await?;

        let sites_config = create_sites_config(
            test_wallet.inner.get_config_path().to_path_buf(),
            walrus_sites_package_id,
            Some(walrus_config.inner.1.clone()),
        )?;

        Ok(TestSetup {
            cluster_state: WalrusSitesClusterState {
                walrus_admin_client,
                sui_cluster_handle,
                system_context,
                walrus_cluster,
                walrus_sites_publisher,
            },
            client: sui_client,
            grpc_client,
            sites_config,
            wallet: test_wallet,
            walrus_config,
            walrus_sites_package_id,
        })
    }

    pub async fn read_blob(&self, blob_id: &BlobId) -> ClientResult<Vec<u8>> {
        self.cluster_state
            .walrus_admin_client
            .inner
            .read_blob::<Primary>(blob_id)
            .await
    }

    pub async fn read_quilt_patches<'a>(
        &self,
        quilt_ids: &[QuiltPatchId],
    ) -> ClientResult<Vec<QuiltStoreBlob<'a>>> {
        self.cluster_state
            .walrus_admin_client
            .inner
            .quilt_client()
            .get_blobs_by_ids(quilt_ids)
            .await
    }

    pub async fn read_quilt_patches_by_identifiers<'a>(
        &self,
        blob_id: &BlobId,
        file_identifiers: &[&str],
    ) -> ClientResult<Vec<QuiltStoreBlob<'a>>> {
        self.cluster_state
            .walrus_admin_client
            .inner
            .quilt_client()
            .get_blobs_by_identifiers(blob_id, file_identifiers)
            .await
    }

    pub async fn read_quilt_metadata(&self, quilt_id: &BlobId) -> ClientResult<QuiltMetadata> {
        self.cluster_state
            .walrus_admin_client
            .inner
            .quilt_client()
            .get_quilt_metadata(quilt_id)
            .await
    }

    /// Waits until the fullnode's indexes include everything executed so far.
    ///
    /// The fullnode indexes checkpoints asynchronously, so the gRPC list APIs (transactions, owned
    /// objects, dynamic fields) can trail transactions that are already final. Reads pinned to a
    /// checkpoint fail with `OutOfRange` until every index has committed that checkpoint.
    async fn wait_for_indexes(&self) -> anyhow::Result<()> {
        const POLL_INTERVAL: Duration = Duration::from_millis(50);
        const TIMEOUT: Duration = Duration::from_secs(60);

        let mut client = self.grpc_client.clone();
        let height = client
            .ledger_client()
            .get_service_info(GetServiceInfoRequest::default())
            .await?
            .into_inner()
            .checkpoint_height
            .context("the fullnode did not report its checkpoint height")?;

        tokio::time::timeout(TIMEOUT, async {
            loop {
                // Any object that always exists works here; 0x6 is the clock.
                let request = GetObjectRequest::default()
                    .with_object_id("0x6")
                    .with_at_checkpoint(height)
                    .with_read_mask(FieldMask::from_paths(["object_id"]));
                match client.ledger_client().get_object(request).await {
                    Ok(_) => return Ok(()),
                    Err(status)
                        if matches!(
                            status.code(),
                            tonic::Code::OutOfRange | tonic::Code::Unavailable
                        ) =>
                    {
                        tokio::time::sleep(POLL_INTERVAL).await
                    }
                    Err(status) => return Err(status.into()),
                }
            }
        })
        .await
        .with_context(|| format!("timed out waiting for checkpoint {height} to be indexed"))?
    }

    /// Returns the transactions that called any of the given `(module, function)` pairs of the
    /// package, oldest first, with the fields selected by `read_mask`.
    async fn transactions_calling(
        &self,
        package: ObjectID,
        functions: &[(&str, &str)],
        read_mask: &[&str],
    ) -> anyhow::Result<Vec<ExecutedTransaction>> {
        self.wait_for_indexes().await?;

        let filter = TransactionFilter::any(
            functions
                .iter()
                .map(|(module, function)| move_call(format!("{package}::{module}::{function}"))),
        );
        let request = ListTransactionsRequest::default()
            .with_read_mask(FieldMask::from_paths(read_mask))
            .with_filter(filter);

        Ok(self
            .grpc_client
            .list_transactions(request)
            .try_filter_map(|frame| std::future::ready(Ok(frame.transaction)))
            .try_collect()
            .await?)
    }

    /// Whether the object currently exists on chain.
    pub async fn object_exists(&self, object_id: ObjectID) -> anyhow::Result<bool> {
        Ok(self.object_bcs(object_id).await?.is_some())
    }

    /// Returns the BCS-encoded contents of a Move object, or `None` if it does not exist.
    async fn object_bcs(&self, object_id: ObjectID) -> anyhow::Result<Option<Vec<u8>>> {
        match self.client.get_object_contents(object_id).await {
            Ok((_, bcs)) => Ok(Some(bcs.value().to_vec())),
            Err(SuiClientError::GrpcError(status)) if status.code() == tonic::Code::NotFound => {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub async fn last_site_created(&self) -> anyhow::Result<SiteFields> {
        let transactions = self
            .transactions_calling(
                self.walrus_sites_package_id,
                &[("site", "new_site")],
                &["effects.changed_objects"],
            )
            .await?;
        let last = transactions
            .last()
            .ok_or(anyhow!("No create site transaction found"))?;

        let site_tag = StructTag {
            address: self.walrus_sites_package_id.into(),
            module: Identifier::from_str("site")?,
            name: Identifier::from_str("Site")?,
            type_params: vec![],
        };
        let site_id = last
            .effects()
            .changed_objects
            .iter()
            .find(|change| {
                change.id_operation() == IdOperation::Created && is_type(change, &site_tag)
            })
            .ok_or(anyhow!("Could not find site"))?
            .object_id()
            .parse()?;

        Ok(self.client.get_sui_object(site_id).await?)
    }

    pub async fn site_resources(&self, site_id: ObjectID) -> anyhow::Result<Vec<SuiResource>> {
        self.wait_for_indexes().await?;

        let mut resource_ids: Vec<ObjectID> = vec![];
        let mut cursor = None;
        loop {
            let page = self
                .client
                .get_dynamic_fields(site_id, cursor, None)
                .await?;
            resource_ids.extend(
                page.fields
                    .into_iter()
                    .filter(|df| {
                        df.name_type
                            .to_canonical_string(false)
                            .ends_with("::site::ResourcePath")
                    })
                    .map(|df| df.field_id),
            );
            if !page.has_next_page {
                break;
            }
            cursor = page.next_cursor;
        }

        Ok(self
            .client
            .get_sui_objects::<ResourceDynamicField>(&resource_ids)
            .await?
            .into_iter()
            .map(|df| df.value)
            .collect())
    }

    /// Fetch a `Vec<u8>`-keyed dynamic field from a site object by its key bytes.
    async fn site_dynamic_field<T: serde::de::DeserializeOwned>(
        &self,
        site_id: ObjectID,
        key: &[u8],
    ) -> anyhow::Result<Option<T>> {
        let vec_u8_tag = TypeTag::Vector(Box::new(TypeTag::U8));
        let df_id = derive_dynamic_field_id(site_id, &vec_u8_tag, &bcs::to_bytes(&key.to_vec())?)?;

        let Some(object_bcs) = self.object_bcs(df_id).await? else {
            return Ok(None);
        };
        let df: SuiDynamicField<Vec<u8>, T> = bcs::from_bytes(&object_bcs)?;
        Ok(Some(df.value))
    }

    /// Fetch the routes dynamic field from a site.
    pub async fn site_routes(&self, site_id: ObjectID) -> anyhow::Result<Option<Routes>> {
        self.site_dynamic_field(site_id, b"routes").await
    }

    /// Fetch the redirects dynamic field from a site.
    pub async fn site_redirects(&self, site_id: ObjectID) -> anyhow::Result<Option<Redirects>> {
        self.site_dynamic_field(site_id, b"redirects").await
    }

    /// Get the current Walrus epoch from the Walrus staking object.
    pub async fn current_walrus_epoch(&self) -> anyhow::Result<u32> {
        let staking_object = self
            .cluster_state
            .walrus_admin_client
            .inner
            .sui_client()
            .read_client
            .get_staking_object()
            .await?;
        Ok(staking_object.epoch())
    }

    /// Get the epoch duration in milliseconds from the Walrus staking object.
    pub async fn epoch_duration_ms(&self) -> anyhow::Result<u64> {
        let staking_object = self
            .cluster_state
            .walrus_admin_client
            .inner
            .sui_client()
            .read_client
            .get_staking_object()
            .await?;
        Ok(staking_object.epoch_duration_millis())
    }

    /// Get the epoch start timestamp from the Walrus staking object.
    /// Returns the estimated start time of the current Walrus epoch.
    pub async fn epoch_start_timestamp(&self) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
        use walrus_sdk::sui::types::move_structs::EpochState;

        let staking_object = self
            .cluster_state
            .walrus_admin_client
            .inner
            .sui_client()
            .read_client
            .get_staking_object()
            .await?;

        let epoch_state = staking_object.epoch_state();
        let estimated_start_of_current_epoch = match epoch_state {
            EpochState::EpochChangeDone(epoch_start)
            | EpochState::NextParamsSelected(epoch_start) => *epoch_start,
            EpochState::EpochChangeSync(_) => chrono::Utc::now(),
        };

        Ok(estimated_start_of_current_epoch)
    }

    /// Get blob information from a blob object ID.
    /// Returns a `TestBlob` struct with the blob's storage information including end_epoch.
    pub async fn get_blob_info(&self, blob_object_id: ObjectID) -> anyhow::Result<TestBlob> {
        Ok(self.client.get_sui_object(blob_object_id).await?)
    }

    /// Get all blob objects owned by the specified address.
    /// Returns a vector of TestBlob structs with their storage information including end_epoch.
    pub async fn get_owned_blobs(
        &self,
        wallet_address: SuiAddress,
    ) -> anyhow::Result<Vec<TestBlob>> {
        self.wait_for_indexes().await?;

        let blob_tag = self.blob_struct_tag()?;
        let mut blob_object_ids: Vec<ObjectID> = vec![];
        let mut cursor = None;
        loop {
            let page = self
                .client
                .get_owned_objects(wallet_address, Some(blob_tag.clone()), cursor)
                .await?;
            blob_object_ids.extend(page.data.into_iter().map(|entry| entry.object_id));
            if !page.has_next_page {
                break;
            }
            cursor = page.next_cursor;
        }

        Ok(self.client.get_sui_objects(&blob_object_ids).await?)
    }

    /// The type of the Walrus `Blob` objects on the test cluster.
    fn blob_struct_tag(&self) -> anyhow::Result<StructTag> {
        Ok(StructTag {
            address: self.cluster_state.system_context.walrus_pkg_id.into(),
            module: Identifier::from_str("blob")?,
            name: Identifier::from_str("Blob")?,
            type_params: vec![],
        })
    }

    /// Wait for all Walrus nodes to reach the specified epoch.
    pub async fn wait_for_epoch(&self, epoch: u32) {
        self.cluster_state
            .walrus_cluster
            .wait_for_nodes_to_reach_epoch(epoch)
            .await;
    }

    /// Get blob object IDs that were extended via `system::extend_blob` calls.
    ///
    /// This queries all transactions that called `extend_blob` on the Walrus system package,
    /// then extracts the mutated Blob object IDs from those transactions.
    pub async fn get_extended_blob_object_ids(&self) -> anyhow::Result<Vec<ObjectID>> {
        let transactions = self
            .transactions_calling(
                self.cluster_state.system_context.walrus_pkg_id,
                &[("system", "extend_blob")],
                &["effects.changed_objects"],
            )
            .await?;

        let blob_tag = self.blob_struct_tag()?;
        transactions
            .iter()
            .flat_map(|tx| &tx.effects().changed_objects)
            .filter(|change| is_mutation(change) && is_type(change, &blob_tag))
            .map(|change| Ok(change.object_id().parse()?))
            .collect()
    }

    /// Returns the transactions that called any of the given `(module, function)` pairs on the
    /// walrus_sites package, oldest first, together with their digests.
    pub async fn transactions_with_functions(
        &self,
        functions: &[(&str, &str)],
    ) -> anyhow::Result<Vec<(String, TransactionData)>> {
        self.transactions_calling(
            self.walrus_sites_package_id,
            functions,
            &["digest", "transaction.bcs"],
        )
        .await?
        .iter()
        .map(|tx| {
            let data = bcs::from_bytes(tx.transaction().bcs().value())?;
            Ok((tx.digest().to_string(), data))
        })
        .collect()
    }

    // ============ Convenient accessors ============

    pub fn sites_config_path(&self) -> &Path {
        self.sites_config.inner.1.as_path()
    }

    pub fn rpc_url(&self) -> &str {
        self.wallet.inner.get_rpc_url()
    }

    pub fn wallet_active_address(&mut self) -> SuiAddress {
        self.wallet.inner.active_address()
    }

    /// Pauses the test and waits for user input, allowing the user to inspect the current
    /// state (e.g., by pasting the fn-url into a Sui explorer in their browser) before continuing.
    pub async fn wait_for_user_input(&mut self) -> anyhow::Result<()> {
        use tokio::io::{self, AsyncBufReadExt, BufReader};
        // Simple readline wait
        let mut stdin = BufReader::new(io::stdin());
        let mut line = String::new();
        println!("FN url: {}", self.rpc_url());
        println!("Wallet address: {}", self.wallet_active_address());
        println!("Press Enter to continue...");
        stdin.read_line(&mut line).await?;
        Ok(())
    }
}

/// Whether the changed object has the given type.
fn is_type(change: &ChangedObject, tag: &StructTag) -> bool {
    StructTag::from_str(change.object_type()).is_ok_and(|object_type| object_type == *tag)
}

/// Whether the object existed before the transaction, and still exists after it.
fn is_mutation(change: &ChangedObject) -> bool {
    change.input_state() == InputObjectState::Exists
        && change.output_state() == OutputObjectState::ObjectWrite
}

/// Compile and publish the `walrus_site` Move package on a local test cluster.
///
/// Two issues prevent a straightforward build-and-publish:
/// 1. Move.toml declares `suins = { r.mvr = "@suins/core" }`, but the custom "testing"
///    environment doesn't match any MVR network. We set `MVR_FALLBACK_NETWORK=testnet`
///    so MVR can resolve the dependency.
/// 2. suins isn't published on the test cluster. We force its named address to `0x0` and
///    use `get_package_bytes(true)` to inline its modules alongside walrus_site — equivalent
///    to `sui client publish --with-unpublished-dependencies`.
async fn publish_walrus_sites(
    sui_client: &RetriableSuiClient,
    publisher: &mut Wallet,
) -> anyhow::Result<ObjectID> {
    const PUBLISH_GAS_BUDGET: u64 = 5_000_000_000;
    const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(60);

    // Build package
    let package_dir = walrus_site_package_without_display()?;
    let mut move_build_config = BuildConfig::new_for_testing();
    // Use a non-matching environment name so the Move.lock [env.testnet] section
    // doesn't resolve walrus_site to a previously-published address.
    move_build_config.environment = Environment::new("testing".to_string(), "testing".to_string());
    // Tell MVR to fall back to testnet for dependency resolution, since the custom
    // "testing" environment name is not a recognized network.
    unsafe { std::env::set_var("MVR_FALLBACK_NETWORK", "testnet") };
    // Force suins named address to 0x0 so its modules compile at address zero
    // and get included inline when publishing. Without this, the compiler assigns
    // a dummy address to the unassigned dependency, making it unreachable on the
    // test cluster. (Newer Sui versions have set_unpublished_deps_to_zero for this.)
    move_build_config
        .config
        .additional_named_addresses
        .insert("suins".to_string(), AccountAddress::ZERO);
    let compiled_modules = move_build_config.build(package_dir.path())?;
    // Include suins modules inline (address 0x0) since suins isn't on the test cluster.
    let modules_bytes = compiled_modules.get_package_bytes(true);

    let wallet_active_address = publisher.active_address();
    let gas_coins = sui_client
        .select_coins(
            wallet_active_address,
            SUI_COIN_TYPE,
            PUBLISH_GAS_BUDGET.into(),
            vec![],
            MAX_GAS_PAYMENT_OBJECTS,
        )
        .await?;
    let gas_price = sui_client.get_reference_gas_price().await?;

    // Tx building
    let mut builder = ProgrammableTransactionBuilder::new();
    let upgrade_cap = builder.publish_upgradeable(
        modules_bytes,
        vec![
            ObjectID::from_hex_literal("0x1").unwrap(),
            ObjectID::from_hex_literal("0x2").unwrap(),
        ],
    );
    builder.transfer_arg(wallet_active_address, upgrade_cap);
    let pt = builder.finish();

    let tx_data = TransactionData::new_programmable(
        wallet_active_address,
        gas_coins.iter().map(|coin| coin.object_ref()).collect(),
        pt,
        PUBLISH_GAS_BUDGET,
        gas_price,
    );

    let signed_tx = publisher.sign_transaction(&tx_data).await;
    let resp = sui_client
        .execute_transaction(signed_tx, "publish_walrus_sites", CHECKPOINT_TIMEOUT)
        .await?;

    if let TransactionEffectsStatus::Failure { error } = resp.effects_status {
        bail!("Publishing walrus sites failed with error:\n{error}");
    };

    resp.object_changes
        .ok_or(anyhow!("No object changes in the publish response."))?
        .into_iter()
        .find_map(|change| match change {
            ObjectChangeEntry::Published { package_id, .. } => Some(package_id),
            _ => None,
        })
        .ok_or(anyhow!("No published package in response."))
}

/// Copies the `walrus_site` Move package to a temporary directory, without the creation of the
/// `Display` object in `init`.
///
/// Since Sui v1.84, the framework aborts when a Display V1 object is created, so the package cannot
/// be published as is.
// TODO: Publish the package directly once the contract no longer creates a Display V1 object.
fn walrus_site_package_without_display() -> anyhow::Result<TempDir> {
    const DISPLAY_STATEMENTS: [&str; 2] = [
        "    let d = init_site_display(&publisher, ctx);\n",
        "    transfer::public_transfer(d, ctx.sender());\n",
    ];

    let package = Path::new(env!("CARGO_MANIFEST_DIR")).join("../move/walrus_site");
    let copy = TempDir::new()?;
    std::fs::create_dir(copy.path().join("sources"))?;
    for dir in ["", "sources"] {
        for entry in std::fs::read_dir(package.join(dir))? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::copy(entry.path(), copy.path().join(dir).join(entry.file_name()))?;
            }
        }
    }

    let site_module = copy.path().join("sources/site.move");
    let mut source = std::fs::read_to_string(&site_module)?;
    for statement in DISPLAY_STATEMENTS {
        if !source.contains(statement) {
            bail!("`init` in site.move has changed; this workaround may no longer be needed");
        }
        source = source.replace(statement, "");
    }
    std::fs::write(site_module, source)?;

    Ok(copy)
}

pub async fn new_wallet_with_sui_and_wal(
    sui_cluster_handle: Arc<TokioMutex<TestClusterHandle>>,
    walrus_sui_client: &SuiContractClient,
) -> anyhow::Result<WithTempDir<Wallet>> {
    #[allow(clippy::inconsistent_digit_grouping)]
    const WAL_FUND: u64 = 1000_000_000_000;

    let test_wallet = new_wallet_on_sui_test_cluster(sui_cluster_handle.clone()).await?;
    walrus_sui_client
        .send_wal(WAL_FUND, test_wallet.inner.active_address())
        .await?;
    Ok(test_wallet)
}

pub fn create_walrus_config(
    walrus_sui_client: &SuiContractClient,
) -> anyhow::Result<WithTempDir<(ContractConfig, PathBuf)>> {
    let read_client = walrus_sui_client.read_client();
    let walrus_config = read_client.contract_config();
    let temp_dir = TempDir::new().expect("able to create a temporary directory");
    let walrus_config_path = temp_dir
        .path()
        .to_path_buf()
        .join("walrus_client_config.yaml");
    let mut walrus_yaml_file = File::create(walrus_config_path.as_path())?;
    serde_yaml::to_writer(&mut walrus_yaml_file, &walrus_config)?;
    Ok(WithTempDir {
        inner: (walrus_config, walrus_config_path.clone()),
        temp_dir,
    })
}

/// Creates a sites config.
///
/// If `walrus_config_path` is `None`, the walrus config will be discovered from default locations
/// (XDG_CONFIG_HOME/walrus, ~/.config/walrus, ~/.walrus).
pub fn create_sites_config(
    wallet_path: PathBuf,
    walrus_sites_package_id: ObjectID,
    walrus_config_path: Option<PathBuf>,
) -> anyhow::Result<WithTempDir<(SitesConfig, PathBuf)>> {
    let temp_dir = TempDir::new().expect("able to create a temporary directory");
    let sites_config_path = temp_dir.path().to_path_buf().join("sites-config.yaml");

    let sites_config = SitesConfig {
        portal: "".to_string(),
        package: Some(walrus_sites_package_id),
        general: GeneralArgs {
            wallet: Some(wallet_path),
            walrus_config: walrus_config_path,
            ..Default::default()
        },
        staking_object: None,
    };
    let mut file = File::create(sites_config_path.as_path())?;
    serde_yaml::to_writer(&mut file, &sites_config)?;
    Ok(WithTempDir {
        inner: (sites_config, sites_config_path),
        temp_dir,
    })
}
