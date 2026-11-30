// Copyright 2024 RustFS Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The table data plane's share of S3 authorization, on the owned request: which object actions
//! map to table metadata actions, which ones need the publication fence, how table listings hide
//! unauthorized objects and seal their cursors, how catalog failures are answered, and how a
//! request reuses the table resolution and fences it already holds.
//!
//! Responsible for: `storage::authorization::table_data_plane` and the multipart authorization
//! functions' use of the publication fence, driven through `RequestEnvelope`.
//! Not responsible for: the table catalog's own storage, or the listing use cases that consume
//! the listing snapshot.
//! Upstream: the owned request fixture, the gating test stores, and the table catalog.
//! Downstream: `storage::authorization` and `storage::access_owned`.

use crate::storage::access_owned::object_commit::{
    CopySourceObject, authorize_complete_multipart_upload, authorize_upload_part_copy,
};
use crate::storage::access_owned::object_write::authorize_upload_part;
use crate::storage::authorization::tests::fixture::{request, server_context};
use crate::storage::authorization::{
    AuthorizationRequest, TABLE_DATA_PLANE_LIST_CURSOR_MAX_ENCODED_LEN, TableDataPlaneListAccess,
    TableDataPlaneListCursorPosition, TableDataPlaneListResource, TableDataPlanePublicationGuards,
    require_owned_reserved_table_object, retain_table_bucket_publication_guard, table_catalog_backend_for_data_plane,
    table_data_plane_admin_action, table_data_plane_content_mutation, table_data_plane_resource_for_request,
    table_publication_guard_error,
};
use crate::storage::storage_api::contract::bucket::{BucketOperations as _, MakeBucketOptions};
use http::Method;
use rustfs_policy::policy::action::{Action, S3Action};
use rustfs_s3_types::S3ErrorCode;
use serial_test::serial;
use std::sync::Arc;

#[test]
fn table_data_plane_admin_action_maps_s3_object_operations() {
    assert_eq!(
        table_data_plane_admin_action(Action::S3Action(S3Action::GetObjectAction)),
        Some(rustfs_policy::policy::action::AdminAction::GetTableMetadataAction)
    );
    assert_eq!(
        table_data_plane_admin_action(Action::S3Action(S3Action::PutObjectAction)),
        Some(rustfs_policy::policy::action::AdminAction::SetTableMetadataAction)
    );
    assert_eq!(
        table_data_plane_admin_action(Action::S3Action(S3Action::PutObjectTaggingAction)),
        Some(rustfs_policy::policy::action::AdminAction::SetTableMetadataAction)
    );
    assert_eq!(
        table_data_plane_admin_action(Action::S3Action(S3Action::DeleteObjectAction)),
        Some(rustfs_policy::policy::action::AdminAction::SetTableMetadataAction)
    );
    assert_eq!(
        table_data_plane_admin_action(Action::S3Action(S3Action::GetObjectTaggingAction)),
        Some(rustfs_policy::policy::action::AdminAction::GetTableMetadataAction)
    );
    assert_eq!(table_data_plane_admin_action(Action::S3Action(S3Action::ListBucketAction)), None);
}

fn table_list_access(allowed: bool) -> TableDataPlaneListAccess {
    TableDataPlaneListAccess {
        bucket: "analytics".to_string(),
        principal_fingerprint: "principal".to_string(),
        snapshot_fingerprint: "snapshot".to_string(),
        cursor_key: [0x42; 32],
        restricted_to_table: false,
        resources: vec![TableDataPlaneListResource {
            resource: crate::table_catalog::TableDataPlaneResource {
                table_bucket: "analytics".to_string(),
                namespace: "sales".to_string(),
                table: "orders".to_string(),
                table_id: "table-id".to_string(),
                warehouse_object_prefix: "tables/table-id/".to_string(),
            },
            allowed,
        }],
    }
}

/// The listing authorization hands its table snapshot to the use case through the request it
/// was given.
#[test]
fn table_list_access_reaches_the_use_case_from_either_edge() {
    let access = TableDataPlaneListAccess::test_listing_fixture("bucket");

    let mut envelope = request(Method::GET).build();
    assert!(envelope.table_list_access().is_none());

    AuthorizationRequest::install_table_list_access(&mut envelope, access);

    assert!(envelope.table_list_access().is_some());
}

#[test]
fn table_list_access_hides_unauthorized_table_objects_and_reserved_metadata() {
    let denied = table_list_access(false);
    assert!(!denied.allows_object("tables/table-id/data/file.parquet"));
    assert!(
        !denied.allows_object(".rustfs-table/warehouses/default/namespaces/sales/tables/orders/metadata/00001.metadata.json")
    );
    assert!(!denied.allows_object(".rustfs-table/private/catalog.json"));
    assert!(denied.allows_object("ordinary/file.txt"));

    let allowed = table_list_access(true);
    assert!(allowed.allows_object("tables/table-id/data/file.parquet"));
    assert!(
        !allowed.allows_object(".rustfs-table/warehouses/default/namespaces/sales/tables/orders/metadata/00001.metadata.json")
    );
    assert!(!allowed.allows_object(".rustfs-table/private/catalog.json"));
}

#[test]
fn table_list_cursor_is_confidential_and_bound_to_the_request_snapshot() {
    let access = table_list_access(true);
    let marker = "tables/hidden/data/file.parquet";
    let token = access
        .encode_cursor(
            "ListObjectsV2",
            "tables/",
            Some("/"),
            1000,
            TableDataPlaneListCursorPosition {
                marker: Some(marker.to_string()),
                version_marker: None,
                common_prefix: None,
            },
        )
        .expect("cursor should encode");
    assert!(!token.contains(marker));
    let decoded = access
        .decode_cursor("ListObjectsV2", "tables/", Some("/"), 1000, &token)
        .expect("cursor should decode");
    assert_eq!(decoded.marker(), Some(marker));

    let mut changed = access.clone();
    changed.snapshot_fingerprint = "changed".to_string();
    assert!(
        changed
            .decode_cursor("ListObjectsV2", "tables/", Some("/"), 1000, &token)
            .is_err()
    );
    assert!(
        access
            .decode_cursor("ListObjectsV2", "other/", Some("/"), 1000, &token)
            .is_err()
    );
    let mut rotated_key = access.clone();
    rotated_key.cursor_key[0] ^= 1;
    assert!(
        rotated_key
            .decode_cursor("ListObjectsV2", "tables/", Some("/"), 1000, &token)
            .is_err()
    );
    assert!(
        access
            .decode_cursor(
                "ListObjectsV2",
                "tables/",
                Some("/"),
                1000,
                &"x".repeat(TABLE_DATA_PLANE_LIST_CURSOR_MAX_ENCODED_LEN + 1),
            )
            .is_err()
    );
}

#[test]
fn reserved_table_metadata_requires_an_active_table_owner() {
    let error = require_owned_reserved_table_object::<()>(
        ".rustfs-table/warehouses/default/namespaces/analytics/tables/events/metadata/00001.metadata.json",
        None,
    )
    .expect_err("unowned reserved metadata must fail closed");
    assert_eq!(error.code(), &S3ErrorCode::AccessDenied);

    assert!(
        require_owned_reserved_table_object("objects/data.parquet", None::<()>)
            .unwrap()
            .is_none()
    );
    assert!(
        require_owned_reserved_table_object(".rustfs-table/metadata.json", Some(()))
            .unwrap()
            .is_some()
    );
}

#[test]
fn table_data_plane_publication_guard_covers_content_mutations_only() {
    for action in [
        S3Action::PutObjectAction,
        S3Action::DeleteObjectAction,
        S3Action::DeleteObjectVersionAction,
        S3Action::RestoreObjectAction,
        S3Action::ReplicateObjectAction,
        S3Action::ReplicateDeleteAction,
        S3Action::PutObjectFanOutAction,
    ] {
        assert!(table_data_plane_content_mutation(Action::S3Action(action)));
    }
    for action in [
        S3Action::GetObjectAction,
        S3Action::PutObjectTaggingAction,
        S3Action::DeleteObjectTaggingAction,
        S3Action::ListBucketAction,
    ] {
        assert!(!table_data_plane_content_mutation(Action::S3Action(action)));
    }
}

/// The message `ApiError::error_code_to_message` writes for `ServiceUnavailable`.
const SERVICE_UNAVAILABLE_MESSAGE: &str = "The service is unavailable. Please retry.";
/// The message `ApiError::error_code_to_message` writes for `InternalError`.
const INTERNAL_ERROR_MESSAGE: &str = "We encountered an internal error, please try again.";

/// Whether the error carries a `Retry-After` response header, which is the only place the
/// gateway's error rendering (`gateway_handlers::error::handler_error`) takes it from.
fn carries_retry_after(err: &rustfs_s3_types::S3Error) -> bool {
    err.headers()
        .is_some_and(|headers| headers.contains_key(http::header::RETRY_AFTER))
}

#[test]
fn table_publication_guard_unavailable_errors_are_retryable() {
    use crate::table_catalog::TableCatalogStoreError;

    for message in [
        "failed to acquire catalog migration lock: Quorum not reached: required 2, achieved 1",
        "failed to acquire catalog migration lock: lock acquisition timed out after 5s",
        "peer unavailable",
        "",
    ] {
        let error = TableCatalogStoreError::Unavailable(message.to_string());
        let err = table_publication_guard_error(error);
        assert_eq!(err.code(), &S3ErrorCode::ServiceUnavailable, "{message}");
        assert_eq!(
            err.status_code().or_else(|| err.code().status_code()),
            Some(http::StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(err.message(), Some(SERVICE_UNAVAILABLE_MESSAGE));
        assert!(!carries_retry_after(&err));
    }
}

#[test]
fn table_publication_guard_non_retryable_errors_stay_internal() {
    use crate::table_catalog::TableCatalogStoreError;

    let message = "temporarily unavailable: timeout: quorum not reached".to_string();
    for error in [
        TableCatalogStoreError::Internal(message.clone()),
        TableCatalogStoreError::Invalid(message.clone()),
        TableCatalogStoreError::Unsupported(message.clone()),
        TableCatalogStoreError::NotFound(message.clone()),
        TableCatalogStoreError::NamespaceNotFound(message.clone()),
        TableCatalogStoreError::TableNotFound(message.clone()),
        TableCatalogStoreError::AlreadyExists(message.clone()),
        TableCatalogStoreError::Conflict(message),
    ] {
        let err = table_publication_guard_error(error);
        assert_eq!(err.code(), &S3ErrorCode::InternalError);
        assert_eq!(
            err.status_code().or_else(|| err.code().status_code()),
            Some(http::StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(err.message(), Some(INTERNAL_ERROR_MESSAGE));
        assert!(!carries_retry_after(&err));
    }
}

#[tokio::test]
#[serial]
async fn table_data_plane_cold_lookup_does_not_wait_for_backup_while_holding_publication() {
    use crate::table_catalog::{TableCatalogObjectBackend as _, TableCatalogStore as _};
    let (_temp_dir, _disk_paths, object_store) = crate::app::gating_test_env::isolated_multi_pool_ecstore().await;
    let bucket = "cold-authorization";
    object_store
        .make_bucket(bucket, &MakeBucketOptions::default())
        .await
        .expect("create table bucket");
    let server_ctx = server_context(object_store.clone());
    let mut request_envelope = request(Method::PUT).server_context(&server_ctx).build();
    let backend = table_catalog_backend_for_data_plane(&request_envelope).expect("request backend");
    let catalog = crate::table_catalog::ConfiguredTableCatalogStore::new_for_test(
        backend.clone(),
        crate::table_catalog::TableCatalogBackingMode::ObjectBacked,
    );
    catalog
        .put_table_bucket(crate::table_catalog::TableBucketEntry {
            vector_bucket_binding: None,
            version: crate::table_catalog::TABLE_CATALOG_ENTRY_VERSION,
            table_bucket: bucket.to_string(),
            catalog_type: crate::table_catalog::TABLE_BUCKET_CATALOG_TYPE.to_string(),
            warehouse_root: format!("s3://{bucket}/"),
            state: crate::table_catalog::TableCatalogEntryState::Active,
            properties: Default::default(),
            active_rename_id: None,
            created_at: None,
            updated_at: None,
        })
        .await
        .expect("newly enabled catalog entry");
    retain_table_bucket_publication_guard(&mut request_envelope, bucket)
        .await
        .expect("S3 owns publication first");
    let backup_guard = backend
        .acquire_write_lock(
            crate::admin::storage_api::RUSTFS_META_BUCKET,
            &crate::table_catalog::TableCatalogObjectPaths::default().catalog_backup_fence_lock_path(bucket),
        )
        .await
        .expect("backup owns its catalog fence");
    let resource = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        table_data_plane_resource_for_request(&mut request_envelope, bucket, "ordinary-object", true),
    )
    .await
    .expect("cold S3 lookup must not wait for the backup catalog fence")
    .expect("resolve newly enabled table bucket");
    assert!(resource.is_none());
    assert!(
        request_envelope
            .table_publication_guards()
            .expect("retained publication")
            .state
            .lock()
            .missing_resources
            .contains(&(bucket.to_string(), "ordinary-object".to_string()))
    );
    drop(backup_guard);
    drop(request_envelope);
    let mut read_request = request(Method::GET).server_context(&server_ctx).build();
    table_data_plane_resource_for_request(&mut read_request, bucket, "ordinary-object", true)
        .await
        .expect("unfenced reads retain normal index initialization");
    assert!(
        backend
            .read_object(
                crate::admin::storage_api::RUSTFS_META_BUCKET,
                &crate::table_catalog::TableCatalogObjectPaths::default().warehouse_index_state_path(bucket),
            )
            .await
            .expect("read initialized index marker")
            .is_some()
    );
}

#[tokio::test]
#[serial]
async fn multipart_parts_skip_table_publication_fence_but_completion_retains_it() {
    let store = crate::app::gating_test_env::shared_gating_ecstore().await;
    let server_ctx = server_context(Arc::clone(&store));
    let bucket = format!("multipart-table-fence-{}", uuid::Uuid::new_v4());
    store
        .make_bucket(&bucket, &MakeBucketOptions::default())
        .await
        .expect("test bucket should be created");
    let policy_json = format!(
        r#"{{"Version":"2012-10-17","Statement":[{{"Effect":"Allow","Principal":{{"AWS":"*"}},"Action":["s3:GetObject","s3:PutObject"],"Resource":["arn:aws:s3:::{bucket}/*"]}}]}}"#
    );
    let mut metadata = (*crate::storage::get_bucket_metadata(&bucket)
        .await
        .expect("new bucket metadata should be cached"))
    .clone();
    metadata.policy_config = Some(serde_json::from_str(&policy_json).expect("test bucket policy should parse"));
    metadata.policy_config_json = policy_json.into_bytes();
    crate::storage::storage_api::set_bucket_metadata(bucket.clone(), metadata)
        .await
        .expect("test bucket policy should be published");

    // UploadPart: upload id `upload-id`, part number 1.
    let mut part_req = request(Method::PUT).req_info().server_context(&server_ctx).build();
    authorize_upload_part(&mut part_req, &server_ctx, &bucket, "object")
        .await
        .expect("anonymous UploadPart should be authorized by the test policy");
    assert!(
        part_req.table_publication_guards().is_none(),
        "staged part data must not retain a table publication fence"
    );

    // UploadPartCopy: upload id `upload-id`, part number 2, source `{bucket}/source`.
    let mut copy_part_req = request(Method::PUT).req_info().server_context(&server_ctx).build();
    authorize_upload_part_copy(
        &mut copy_part_req,
        &server_ctx,
        &bucket,
        "object",
        Some(CopySourceObject {
            bucket: &bucket,
            key: "source",
            version_id: None,
        }),
    )
    .await
    .expect("anonymous UploadPartCopy should be authorized by the test policy");
    assert!(
        copy_part_req.table_publication_guards().is_none(),
        "staged copied part data must not retain a table publication fence"
    );

    // CompleteMultipartUpload: upload id `upload-id`, an empty part list, no `If-Match`.
    let mut complete_req = request(Method::POST).req_info().server_context(&server_ctx).build();
    authorize_complete_multipart_upload(&mut complete_req, &server_ctx, &bucket, "object", false)
        .await
        .expect("anonymous CompleteMultipartUpload should be authorized by the test policy");
    let bucket_fence = (bucket, crate::table_catalog::default_table_bucket_publication_lock_path());
    let guards = complete_req
        .table_publication_guards()
        .expect("completion should retain a table publication fence");
    assert!(guards.state.lock().keys.contains(&bucket_fence));
}

#[tokio::test]
async fn table_data_plane_request_reuses_table_resource_for_distinct_object_while_commit_waits() {
    let resource = crate::table_catalog::TableDataPlaneResource {
        table_bucket: "warehouse".to_string(),
        namespace: "analytics".to_string(),
        table: "events".to_string(),
        table_id: "table-id".to_string(),
        warehouse_object_prefix: "tables/table-id/".to_string(),
    };
    let cached_key = ("warehouse".to_string(), "tables/table-id/".to_string());
    let requested_key = ("warehouse".to_string(), "tables/table-id/data/part-00002.parquet".to_string());
    let retained = TableDataPlanePublicationGuards::default();
    retained.state.lock().resources.insert(cached_key, resource.clone());

    let publication_lock = Arc::new(tokio::sync::Mutex::new(()));
    let request_publication_guard = Arc::clone(&publication_lock).lock_owned().await;
    retained.state.lock().guards.push(Box::new(request_publication_guard));
    let mut req = request(Method::PUT).extension(retained.clone()).build();

    let catalog_lock = Arc::new(tokio::sync::Mutex::new(()));
    let commit_started = Arc::new(tokio::sync::Notify::new());
    let commit_catalog_lock = Arc::clone(&catalog_lock);
    let commit_publication_lock = Arc::clone(&publication_lock);
    let commit_started_signal = Arc::clone(&commit_started);
    let commit = tokio::spawn(async move {
        let _catalog_guard = commit_catalog_lock.lock().await;
        commit_started_signal.notify_one();
        let _publication_guard = commit_publication_lock.lock().await;
    });
    commit_started.notified().await;

    let resolved = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        table_data_plane_resource_for_request(&mut req, &requested_key.0, &requested_key.1, true),
    )
    .await
    .expect("cached table resolution must not wait for the catalog lock")
    .expect("cached table resolution should succeed");
    assert_eq!(resolved, Some(resource));

    retained.state.lock().guards.clear();
    tokio::time::timeout(std::time::Duration::from_secs(1), commit)
        .await
        .expect("commit should continue after the request releases its publication guard")
        .expect("commit task should join");
}

#[tokio::test]
async fn table_data_plane_request_reuses_reserved_warehouse_resource() {
    let resource = crate::table_catalog::TableDataPlaneResource {
        table_bucket: "warehouse".to_string(),
        namespace: "analytics".to_string(),
        table: "events".to_string(),
        table_id: "table-id".to_string(),
        warehouse_object_prefix: ".rustfs-table/custom-warehouse/events/".to_string(),
    };
    let retained = TableDataPlanePublicationGuards::default();
    retained.state.lock().resources.insert(
        (resource.table_bucket.clone(), resource.warehouse_object_prefix.clone()),
        resource.clone(),
    );
    let mut req = request(Method::GET).extension(retained).build();

    let resolved = table_data_plane_resource_for_request(
        &mut req,
        "warehouse",
        ".rustfs-table/custom-warehouse/events/data/part-00001.parquet",
        true,
    )
    .await
    .expect("a reserved-prefix warehouse object should use ordinary table resolution");

    assert_eq!(resolved, Some(resource));
}

#[tokio::test]
async fn table_data_plane_request_reuses_absence_while_bucket_publication_guard_is_held() {
    let key = ("warehouse".to_string(), "tables/new-table/data/file.parquet".to_string());
    let bucket_fence = (key.0.clone(), crate::table_catalog::default_table_bucket_publication_lock_path());
    let retained = TableDataPlanePublicationGuards::default();
    {
        let mut state = retained.state.lock();
        state.keys.insert(bucket_fence);
        state.missing_resources.insert(key.clone());
    }

    let publication_lock = Arc::new(tokio::sync::Mutex::new(()));
    let request_publication_guard = Arc::clone(&publication_lock).lock_owned().await;
    retained.state.lock().guards.push(Box::new(request_publication_guard));
    let mut req = request(Method::PUT).extension(retained.clone()).build();

    let commit_publication_lock = Arc::clone(&publication_lock);
    let commit = tokio::spawn(async move {
        let _publication_guard = commit_publication_lock.lock().await;
    });
    tokio::task::yield_now().await;

    let resolved = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        table_data_plane_resource_for_request(&mut req, &key.0, &key.1, true),
    )
    .await
    .expect("cached absence must not reread the catalog while publication waits")
    .expect("cached absence should resolve successfully");
    assert!(resolved.is_none());

    retained.state.lock().guards.clear();
    tokio::time::timeout(std::time::Duration::from_secs(1), commit)
        .await
        .expect("publication should continue after the request releases its bucket guard")
        .expect("publication task should join");
}

fn test_table_credential(bucket: &str, table_id: &str, scope_prefix: &str) -> rustfs_credentials::Credentials {
    rustfs_credentials::Credentials {
        access_key: "temp-access-key".to_string(),
        secret_key: "temp-secret-key".to_string(),
        session_token: "temp-session-token".to_string(),
        expiration: Some(time::OffsetDateTime::now_utc() + time::Duration::minutes(5)),
        status: "Active".to_string(),
        parent_user: "catalog-user".to_string(),
        groups: None,
        claims: Some(std::collections::HashMap::from([
            (
                crate::table_catalog::TABLE_CREDENTIAL_TABLE_BUCKET_CLAIM.to_string(),
                serde_json::Value::String(bucket.to_string()),
            ),
            (
                crate::table_catalog::TABLE_CREDENTIAL_TABLE_ID_CLAIM.to_string(),
                serde_json::Value::String(table_id.to_string()),
            ),
            (
                crate::table_catalog::TABLE_CREDENTIAL_SCOPE_PREFIX_CLAIM.to_string(),
                serde_json::Value::String(scope_prefix.to_string()),
            ),
        ])),
        name: None,
        description: None,
    }
}

#[test]
fn table_storage_credentials_match_only_bound_table_identity_and_prefix() {
    let resource = crate::table_catalog::TableDataPlaneResource {
        table_bucket: "analytics".to_string(),
        namespace: "sales".to_string(),
        table: "orders".to_string(),
        table_id: "table-1".to_string(),
        warehouse_object_prefix: "tables/orders/".to_string(),
    };
    let matching = test_table_credential("analytics", "table-1", "s3://analytics/tables/orders/");
    let binding = crate::storage::authorization::parse_table_credential_binding(&matching)
        .expect("valid table claims")
        .expect("table credential binding");
    assert!(binding.matches_resource(&resource));

    let recreated = crate::table_catalog::TableDataPlaneResource {
        table_id: "table-2".to_string(),
        ..resource.clone()
    };
    assert!(!binding.matches_resource(&recreated));

    let moved_prefix = crate::table_catalog::TableDataPlaneResource {
        warehouse_object_prefix: "tables/orders-v2/".to_string(),
        ..resource.clone()
    };
    assert!(!binding.matches_resource(&moved_prefix));

    let other_bucket = crate::table_catalog::TableDataPlaneResource {
        table_bucket: "other-bucket".to_string(),
        ..resource
    };
    assert!(!binding.matches_resource(&other_bucket));
}

#[test]
fn table_storage_credentials_malformed_claims_fail_closed_without_affecting_ordinary_credentials() {
    let ordinary = rustfs_credentials::Credentials {
        access_key: "ordinary".to_string(),
        secret_key: "ordinary-secret".to_string(),
        status: "Active".to_string(),
        ..Default::default()
    };
    assert!(
        crate::storage::authorization::parse_table_credential_binding(&ordinary)
            .expect("ordinary credential")
            .is_none()
    );

    let mut missing_table_id = test_table_credential("analytics", "table-1", "s3://analytics/tables/orders/");
    missing_table_id
        .claims
        .as_mut()
        .expect("claims")
        .remove(crate::table_catalog::TABLE_CREDENTIAL_TABLE_ID_CLAIM);
    assert!(crate::storage::authorization::parse_table_credential_binding(&missing_table_id).is_err());

    let mut static_with_table_claims = test_table_credential("analytics", "table-1", "s3://analytics/tables/orders/");
    static_with_table_claims.session_token.clear();
    assert!(crate::storage::authorization::parse_table_credential_binding(&static_with_table_claims).is_err());
}

#[test]
fn table_storage_credentials_scope_must_be_canonical_and_bound_to_claimed_bucket() {
    for invalid_scope in [
        "s3://analytics/tables/orders",
        "s3://analytics/",
        "s3://analytics//tables/orders/",
        "s3://analytics/tables//orders/",
        "s3://analytics/tables/./orders/",
        "s3://analytics/tables/../orders/",
        "s3://analytics/tables\\orders/",
        "s3://analytics/.rustfs-table/warehouses/default/",
        "s3://other-bucket/tables/orders/",
    ] {
        let credential = test_table_credential("analytics", "table-1", invalid_scope);
        assert!(
            crate::storage::authorization::parse_table_credential_binding(&credential).is_err(),
            "invalid scope must be rejected: {invalid_scope}"
        );
    }
}

#[test]
fn table_storage_credentials_restricted_list_hides_objects_outside_bound_table() {
    let mut restricted = table_list_access(true);
    restricted.restricted_to_table = true;
    assert!(restricted.allows_object("tables/table-id/data/file.parquet"));
    assert!(!restricted.allows_object("ordinary/file.txt"));
    assert!(!restricted.allows_object("tables/other-table/data/file.parquet"));
}

#[test]
#[serial]
fn table_storage_credentials_reject_recreated_table_across_data_plane_operations() {
    crate::app::gating_test_env::run_large_stack_test("table-storage-credentials-recreated-table", || async {
        use crate::storage::access_owned::listing_multipart::{
            CreateMultipartAuthorization, authorize_abort_multipart_upload, authorize_create_multipart_upload,
            authorize_list_objects_v2, authorize_list_parts,
        };
        use crate::storage::access_owned::object_commit::{CopyObjectAuthorization, authorize_copy_object};
        use crate::storage::access_owned::object_misc::authorize_delete_object;
        use crate::storage::access_owned::object_read::{authorize_get_object, authorize_head_object};
        use crate::storage::access_owned::object_write::{PutObjectAuthorization, authorize_put_object};
        use crate::storage::authorization::authorize_bucket_request;
        use crate::storage::authorization::tests::fixture::TestKms;
        use crate::storage::req_info::ReqInfo;
        use crate::storage::storage_api::runtime_sources_consumer::{AppContext, IamInterface, ServerContextSlot};
        use crate::table_catalog::{
            ConfiguredTableCatalogStore, Namespace, TABLE_BUCKET_CATALOG_TYPE, TABLE_CATALOG_ENTRY_VERSION, TableBucketEntry,
            TableCatalogBackingMode, TableCatalogEntryState, TableCatalogStore as _, TableEntry, synthetic_namespace_entry,
            table_bucket_marker_json,
        };
        use rustfs_iam::store::Store as _;
        use rustfs_iam::store::object::ObjectStore;
        use rustfs_iam::sys::{IamSys, SESSION_POLICY_NAME};
        use rustfs_madmin::{AccountStatus, AddOrUpdateUserReq};
        use rustfs_policy::auth::get_new_credentials_with_metadata;
        use std::collections::HashMap;
        use time::OffsetDateTime;

        struct ReadyIam(Arc<IamSys<ObjectStore>>);
        impl IamInterface for ReadyIam {
            fn handle(&self) -> Arc<IamSys<ObjectStore>> {
                self.0.clone()
            }
            fn is_ready(&self) -> bool {
                true
            }
        }

        let (_temp_dir, _disk_paths, store) = crate::app::gating_test_env::isolated_multi_pool_ecstore().await;
        ObjectStore::new(store.clone())
            .save_iam_config(
                serde_json::json!({"version": 1}),
                format!("{}/format.json", *rustfs_iam::store::object::IAM_CONFIG_PREFIX),
            )
            .await
            .expect("seed IAM format");
        let iam = rustfs_iam::build_iam_sys(store.clone()).await.expect("initialize IAM");
        iam.create_user(
            "table-writer",
            &AddOrUpdateUserReq {
                secret_key: "table-writer-secret".to_string(),
                policy: None,
                status: AccountStatus::Enabled,
            },
        )
        .await
        .expect("create user");
        let regular_user = iam.get_user("table-writer").await.expect("load user").credentials;
        let regular_parent = rustfs_credentials::Credentials {
            access_key: "table-writer".to_string(),
            secret_key: "table-writer-secret".to_string(),
            status: "on".to_string(),
            ..Default::default()
        };
        let default_root_cred = rustfs_credentials::Credentials {
            access_key: "root-admin-key".to_string(),
            secret_key: "root-admin-secret".to_string(),
            status: "on".to_string(),
            ..Default::default()
        };

        let bucket = "analytics-recreated-auth";
        let other_bucket = "tenant-other-bucket";
        for name in [bucket, other_bucket] {
            store
                .make_bucket(name, &MakeBucketOptions::default())
                .await
                .expect("create bucket");
            store
                .update_bucket_metadata_config(
                    name,
                    crate::storage::storage_api::ecstore_bucket::metadata::BUCKET_TABLE_CONFIG,
                    table_bucket_marker_json().expect("table bucket marker"),
                )
                .await
                .expect("enable table bucket marker");
        }

        let full_table_policy = serde_json::json!({
            "Version": "2012-10-17",
            "Statement": [
                {
                    "Effect": "Allow",
                    "Action": [
                        "s3:GetObject",
                        "s3:PutObject",
                        "s3:DeleteObject",
                        "s3:AbortMultipartUpload",
                        "s3:ListMultipartUploadParts",
                        "s3:ListBucket",
                        "s3:ListBucketMultipartUploads",
                        "s3:GetBucketLocation",
                        "s3:DeleteBucket"
                    ],
                    "Resource": [
                        format!("arn:aws:s3:::{bucket}"),
                        format!("arn:aws:s3:::{bucket}/*"),
                        format!("arn:aws:s3:::{other_bucket}"),
                        format!("arn:aws:s3:::{other_bucket}/*")
                    ]
                },
                {
                    "Effect": "Allow",
                    "Action": [
                        "admin:GetTableMetadata",
                        "admin:SetTableMetadata"
                    ],
                    "Resource": [
                        format!("arn:aws:s3:::{bucket}/namespaces/sales/tables/*"),
                        format!("arn:aws:s3:::{other_bucket}/namespaces/sales/tables/*")
                    ]
                }
            ]
        });
        iam.set_policy(
            "table-writer-policy",
            rustfs_policy::policy::Policy::parse_config(&serde_json::to_vec(&full_table_policy).expect("policy bytes"))
                .expect("parse policy"),
        )
        .await
        .expect("store policy");
        iam.policy_db_set("table-writer", rustfs_iam::store::UserType::Reg, false, "table-writer-policy")
            .await
            .expect("attach policy");

        let app_ctx = Arc::new(AppContext::new(
            Arc::clone(&store),
            Arc::new(ReadyIam(Arc::clone(&iam))),
            Arc::new(TestKms),
        ));
        let _ = app_ctx.publish_action_credentials(default_root_cred.clone());
        let root_cred = app_ctx.action_credentials().get().unwrap_or(default_root_cred);
        let slot = ServerContextSlot::new();
        assert!(slot.install(app_ctx));

        let seed_req = request(Method::GET).server_context(&slot).build();
        let backend = table_catalog_backend_for_data_plane(&seed_req).expect("catalog backend");
        let catalog = ConfiguredTableCatalogStore::new_for_test(backend, TableCatalogBackingMode::ObjectBacked);
        let sales_ns = Namespace::parse("sales").expect("parse namespace");
        for name in [bucket, other_bucket] {
            catalog
                .put_table_bucket(TableBucketEntry {
                    vector_bucket_binding: None,
                    version: TABLE_CATALOG_ENTRY_VERSION,
                    table_bucket: name.to_string(),
                    catalog_type: TABLE_BUCKET_CATALOG_TYPE.to_string(),
                    warehouse_root: format!("s3://{name}/"),
                    state: TableCatalogEntryState::Active,
                    properties: Default::default(),
                    active_rename_id: None,
                    created_at: None,
                    updated_at: None,
                })
                .await
                .expect("put table bucket");
            catalog
                .create_namespace(synthetic_namespace_entry(name, &sales_ns))
                .await
                .expect("create namespace");
        }

        let shared_warehouse = format!("s3://{bucket}/tables/shared-orders");
        let shared_prefix = format!("s3://{bucket}/tables/shared-orders/");
        let object_key = "tables/shared-orders/data/part-00000.parquet";
        let copy_dest_key = "tables/shared-orders/data/copied-00000.parquet";
        let staging_key = "tables/shared-orders/data/source-00000.parquet";
        let other_table_key = "tables/other-orders/data/part-00000.parquet";
        let ordinary_key = "ordinary/file.txt";
        let old_metadata_key = ".rustfs-table/warehouses/default/namespaces/sales/tables/orders/metadata/00001-old.metadata.json";
        let new_metadata_key = ".rustfs-table/warehouses/default/namespaces/sales/tables/orders/metadata/00001-new.metadata.json";

        let make_table_entry =
            |target_bucket: &str, table: &str, table_id: &str, warehouse_location: &str, version_token: &str| TableEntry {
                vector_head_binding: None,
                vector_index_definition: None,
                vector_maintenance_binding: None,
                version: TABLE_CATALOG_ENTRY_VERSION,
                table_bucket: target_bucket.to_string(),
                namespace: "sales".to_string(),
                table: table.to_string(),
                table_id: table_id.to_string(),
                table_uuid: table_id.to_string(),
                format: "ICEBERG".to_string(),
                format_version: 2,
                warehouse_location: warehouse_location.to_string(),
                metadata_location: format!(
                    ".rustfs-table/warehouses/default/namespaces/sales/tables/{table}/metadata/{version_token}.metadata.json"
                ),
                version_token: version_token.to_string(),
                generation: 1,
                state: TableCatalogEntryState::Active,
                properties: Default::default(),
                created_at: None,
                updated_at: None,
            };

        let old_table_id = "11111111-1111-1111-1111-111111111111";
        let new_table_id = "22222222-2222-2222-2222-222222222222";
        catalog
            .create_table(make_table_entry(bucket, "orders", old_table_id, &shared_warehouse, "00001-old"))
            .await
            .expect("create old table");
        catalog
            .create_table(make_table_entry(
                bucket,
                "other_orders",
                "33333333-3333-3333-3333-333333333333",
                &format!("s3://{bucket}/tables/other-orders"),
                "00001-other",
            ))
            .await
            .expect("create sibling table");
        catalog
            .create_table(make_table_entry(
                other_bucket,
                "orders",
                "44444444-4444-4444-4444-444444444444",
                &format!("s3://{other_bucket}/tables/shared-orders"),
                "00001-tenant",
            ))
            .await
            .expect("create cross-tenant table");

        let issue_session = |parent: &rustfs_credentials::Credentials, table_id: Option<&str>, scope_prefix: Option<&str>| {
            let iam = Arc::clone(&iam);
            let parent = parent.clone();
            let signing_secret = root_cred.secret_key.clone();
            let full_table_policy = full_table_policy.clone();
            let table_id = table_id.map(str::to_owned);
            let scope_prefix = scope_prefix.map(str::to_owned);
            async move {
                let policy_buf = serde_json::to_vec(&full_table_policy).expect("serialize session policy");
                let expiration = OffsetDateTime::now_utc() + time::Duration::minutes(10);
                let mut claims = HashMap::from([
                    (
                        "exp".to_string(),
                        serde_json::Value::Number(serde_json::Number::from(expiration.unix_timestamp())),
                    ),
                    ("parent".to_string(), serde_json::Value::String(parent.access_key.clone())),
                    (
                        SESSION_POLICY_NAME.to_string(),
                        serde_json::Value::String(base64_simd::URL_SAFE_NO_PAD.encode_to_string(&policy_buf)),
                    ),
                ]);
                if let (Some(table_id), Some(scope_prefix)) = (table_id, scope_prefix) {
                    claims.insert(
                        crate::table_catalog::TABLE_CREDENTIAL_TABLE_BUCKET_CLAIM.to_string(),
                        serde_json::Value::String(bucket.to_string()),
                    );
                    claims.insert(
                        crate::table_catalog::TABLE_CREDENTIAL_TABLE_ID_CLAIM.to_string(),
                        serde_json::Value::String(table_id),
                    );
                    claims.insert(
                        crate::table_catalog::TABLE_CREDENTIAL_SCOPE_PREFIX_CLAIM.to_string(),
                        serde_json::Value::String(scope_prefix),
                    );
                }
                let mut cred = get_new_credentials_with_metadata(&claims, &signing_secret).expect("generate temp credential");
                cred.parent_user = parent.access_key.clone();
                iam.set_temp_user_from_parent(&cred, &parent)
                    .await
                    .expect("register temp credential");
                cred
            }
        };

        let old_cred = issue_session(&regular_parent, Some(old_table_id), Some(&shared_prefix)).await;
        let old_root_vended_cred = issue_session(&root_cred, Some(old_table_id), Some(&shared_prefix)).await;
        let ordinary_sts = issue_session(&regular_parent, None, None).await;

        let build_env = |method: Method, cred: &rustfs_credentials::Credentials, is_owner: bool| {
            request(method)
                .server_context(&slot)
                .extension(ReqInfo {
                    cred: Some(cred.clone()),
                    is_owner,
                    ..Default::default()
                })
                .build()
        };

        let check_all_ops = |cred: rustfs_credentials::Credentials, is_owner: bool, metadata_key: &'static str| {
            let slot = Arc::clone(&slot);
            async move {
                let mut get_req = build_env(Method::GET, &cred, is_owner);
                let get_res = authorize_get_object(&slot, &mut get_req, bucket, object_key, None).await;

                let mut get_meta_req = build_env(Method::GET, &cred, is_owner);
                let get_meta_res = authorize_get_object(&slot, &mut get_meta_req, bucket, metadata_key, None).await;

                let mut head_req = build_env(Method::HEAD, &cred, is_owner);
                let head_res = authorize_head_object(&slot, &mut head_req, bucket, object_key, None).await;

                let mut put_req = build_env(Method::PUT, &cred, is_owner);
                let put_res = authorize_put_object(
                    &mut put_req,
                    &slot,
                    PutObjectAuthorization {
                        bucket,
                        key: object_key,
                        version_id: None,
                        retain_until: None,
                        specific_etag: false,
                        legal_hold: false,
                        retention: false,
                        post: false,
                    },
                    |_| Ok(()),
                )
                .await;

                let mut delete_req = build_env(Method::DELETE, &cred, is_owner);
                let delete_res = authorize_delete_object(&slot, &mut delete_req, bucket, object_key, None).await;

                let mut copy_req = build_env(Method::PUT, &cred, is_owner);
                let copy_res = authorize_copy_object(
                    &mut copy_req,
                    &slot,
                    CopyObjectAuthorization {
                        bucket,
                        key: copy_dest_key,
                        source: Some(CopySourceObject {
                            bucket,
                            key: staging_key,
                            version_id: None,
                        }),
                        query_version: None,
                        tagging: None,
                        tagging_directive: None,
                        retain_until: None,
                        legal_hold: false,
                        retention: false,
                    },
                )
                .await;

                let mut create_mpu_req = build_env(Method::POST, &cred, is_owner);
                let create_mpu_res = authorize_create_multipart_upload(
                    &slot,
                    &mut create_mpu_req,
                    CreateMultipartAuthorization {
                        bucket,
                        key: object_key,
                        query_version: None,
                        retain_until: None,
                        legal_hold_present: false,
                        retention_present: false,
                    },
                )
                .await;

                let mut upload_part_req = build_env(Method::PUT, &cred, is_owner);
                let upload_part_res = authorize_upload_part(&mut upload_part_req, &slot, bucket, object_key).await;

                let mut upload_part_copy_req = build_env(Method::PUT, &cred, is_owner);
                let upload_part_copy_res = authorize_upload_part_copy(
                    &mut upload_part_copy_req,
                    &slot,
                    bucket,
                    object_key,
                    Some(CopySourceObject {
                        bucket,
                        key: staging_key,
                        version_id: None,
                    }),
                )
                .await;

                let mut list_parts_req = build_env(Method::GET, &cred, is_owner);
                let list_parts_res = authorize_list_parts(&slot, &mut list_parts_req, bucket, object_key).await;

                let mut complete_mpu_req = build_env(Method::POST, &cred, is_owner);
                let complete_mpu_res =
                    authorize_complete_multipart_upload(&mut complete_mpu_req, &slot, bucket, object_key, false).await;

                let mut abort_mpu_req = build_env(Method::DELETE, &cred, is_owner);
                let abort_mpu_res = authorize_abort_multipart_upload(&slot, &mut abort_mpu_req, bucket, object_key).await;

                let mut list_req = build_env(Method::GET, &cred, is_owner);
                let list_res = authorize_list_objects_v2(&slot, &mut list_req, bucket).await;

                (
                    [
                        ("GetObject", get_res),
                        ("GetMetadataObject", get_meta_res),
                        ("HeadObject", head_res),
                        ("PutObject", put_res),
                        ("DeleteObject", delete_res),
                        ("CopyObject", copy_res),
                        ("CreateMultipartUpload", create_mpu_res),
                        ("UploadPart", upload_part_res),
                        ("UploadPartCopy", upload_part_copy_res),
                        ("ListParts", list_parts_res),
                        ("CompleteMultipartUpload", complete_mpu_res),
                        ("AbortMultipartUpload", abort_mpu_res),
                        ("ListObjectsV2", list_res),
                    ],
                    list_req,
                )
            }
        };

        let (active_ops, active_list_req) = check_all_ops(old_cred.clone(), false, old_metadata_key).await;
        for (op, res) in active_ops {
            res.unwrap_or_else(|err| panic!("old session should succeed on active old table for {op}: {err:?}"));
        }
        let active_list_access = active_list_req
            .table_list_access()
            .expect("table list access should be installed");
        assert!(active_list_access.allows_object(object_key));
        assert!(!active_list_access.allows_object(other_table_key));
        assert!(!active_list_access.allows_object(ordinary_key));

        let mut bound_loc_req = build_env(Method::GET, &old_cred, false);
        authorize_bucket_request(&mut bound_loc_req, bucket, Action::S3Action(S3Action::GetBucketLocationAction))
            .await
            .expect("old session should allow GetBucketLocation on its bound bucket");

        let mut other_loc_req = build_env(Method::GET, &old_cred, false);
        assert_eq!(
            authorize_bucket_request(&mut other_loc_req, other_bucket, Action::S3Action(S3Action::GetBucketLocationAction),)
                .await
                .expect_err("table session must reject GetBucketLocation on another bucket")
                .code(),
            &S3ErrorCode::AccessDenied
        );

        let mut delete_bucket_req = build_env(Method::DELETE, &old_cred, false);
        assert_eq!(
            authorize_bucket_request(&mut delete_bucket_req, bucket, Action::S3Action(S3Action::DeleteBucketAction))
                .await
                .expect_err("table session must reject bucket mutation actions")
                .code(),
            &S3ErrorCode::AccessDenied
        );

        for (target_bucket, target_key) in [(bucket, other_table_key), (bucket, ordinary_key), (other_bucket, object_key)] {
            let mut cross_get = build_env(Method::GET, &old_cred, false);
            let err = authorize_get_object(&slot, &mut cross_get, target_bucket, target_key, None)
                .await
                .expect_err("table session must reject sibling, ordinary, and cross-tenant objects");
            assert_eq!(err.code(), &S3ErrorCode::AccessDenied);
        }

        catalog.drop_table(bucket, "sales", "orders").await.expect("drop old table");
        catalog
            .create_table(make_table_entry(bucket, "orders", new_table_id, &shared_warehouse, "00001-new"))
            .await
            .expect("recreate table at same warehouse");
        let new_cred = issue_session(&regular_parent, Some(new_table_id), Some(&shared_prefix)).await;
        assert!(old_cred.is_valid(), "old session must still be unexpired during probe");

        for (label, stale_cred, is_owner) in [
            ("user-parented old session", old_cred.clone(), false),
            ("root-parented old session", old_root_vended_cred.clone(), true),
        ] {
            let (stale_ops, _) = check_all_ops(stale_cred, is_owner, new_metadata_key).await;
            for (op, res) in stale_ops {
                let err = res.expect_err(&format!("{label} must be denied on recreated table for {op}"));
                assert_eq!(err.code(), &S3ErrorCode::AccessDenied, "unexpected error code for {label} {op}");
            }
        }

        let mut copy_from_recreated = build_env(Method::PUT, &old_cred, false);
        assert_eq!(
            authorize_copy_object(
                &mut copy_from_recreated,
                &slot,
                CopyObjectAuthorization {
                    bucket,
                    key: other_table_key,
                    source: Some(CopySourceObject {
                        bucket,
                        key: object_key,
                        version_id: None,
                    }),
                    query_version: None,
                    tagging: None,
                    tagging_directive: None,
                    retain_until: None,
                    legal_hold: false,
                    retention: false,
                },
            )
            .await
            .expect_err("old session must not copy from recreated table")
            .code(),
            &S3ErrorCode::AccessDenied
        );

        for (label, cred, is_owner) in [
            ("new session", new_cred.clone(), false),
            ("ordinary user", regular_user.clone(), false),
            ("ordinary STS session", ordinary_sts.clone(), false),
            ("root owner", root_cred.clone(), true),
        ] {
            let (ops, _) = check_all_ops(cred, is_owner, new_metadata_key).await;
            for (op, res) in ops {
                res.unwrap_or_else(|err| panic!("{label} should succeed on recreated table for {op}: {err:?}"));
            }
        }

        let current = catalog
            .load_table(bucket, "sales", "orders")
            .await
            .expect("load recreated table")
            .expect("recreated table must exist");
        assert_eq!(current.table_id, new_table_id);
        assert_eq!(current.version_token, "00001-new");
        assert_eq!(current.generation, 1);
        assert_eq!(current.metadata_location, new_metadata_key);
    });
}
