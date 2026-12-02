//! Extension-scoped persistent KV storage (`astrcode.storage.*`).

use std::{
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
};

use astrcode_core::config::defaults::extension_data_dir;
use astrcode_extension_sdk::{
    host::{
        Acknowledgement, HOST_STORAGE_VALUE_MAX_BYTES, HostOperation, HostStorageDeleteOutput,
        HostStorageDeleteRequest, HostStorageGetOutput, HostStorageGetRequest,
        HostStorageListOutput, HostStorageListRequest, HostStorageSetRequest,
        internal::HostOperationGroup, validate_storage_key,
    },
    hostpaths::write_file_atomic,
    wire::{ErrorPayload, WireErrorCode},
};
use serde_json::Value;

use super::{
    InvokeContext, acknowledgement, backend_unavailable, context::SessionStateWriteGates, dispatch,
    invalid_group_operation, io_error, run_blocking_io, run_blocking_io_to_completion,
};

pub(super) async fn invoke(
    operation: HostOperation,
    input: &Value,
    ctx: &InvokeContext,
    global_store_dir: Option<&Path>,
    write_gates: &SessionStateWriteGates,
) -> Result<Value, ErrorPayload> {
    match operation {
        HostOperation::StorageGet => {
            dispatch(operation, input, |request| {
                get_value(request, ctx, global_store_dir, write_gates)
            })
            .await
        },
        HostOperation::StorageSet => {
            dispatch(operation, input, |request| {
                set_value(request, ctx, global_store_dir, write_gates)
            })
            .await
        },
        HostOperation::StorageDelete => {
            dispatch(operation, input, |request| {
                delete_value(request, ctx, global_store_dir, write_gates)
            })
            .await
        },
        HostOperation::StorageList => {
            dispatch(operation, input, |request| {
                list_keys(request, ctx, global_store_dir)
            })
            .await
        },
        _ => Err(invalid_group_operation(
            operation,
            HostOperationGroup::Storage,
        )),
    }
}

fn validate_extension_id(extension_id: &str) -> Result<(), ErrorPayload> {
    if extension_id.is_empty()
        || matches!(extension_id, "." | "..")
        || extension_id.contains(['/', '\\', '\0'])
    {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "invalid extension_id for storage scope",
        ));
    }
    Ok(())
}

fn kv_root(global_store_dir: Option<&Path>, extension_id: &str) -> Result<PathBuf, ErrorPayload> {
    validate_extension_id(extension_id)?;
    let base = global_store_dir
        .ok_or_else(|| backend_unavailable("global_store_dir backend is not configured"))?;
    Ok(extension_data_dir(base, extension_id).join("kv"))
}

fn key_path(
    global_store_dir: Option<&Path>,
    extension_id: &str,
    key: &str,
) -> Result<PathBuf, ErrorPayload> {
    // Re-validate at the filesystem boundary before any read/write/delete; wire deserializers
    // cannot be the sole guard against corrupt/legacy callers.
    validate_storage_key(key)
        .map_err(|message| ErrorPayload::new(WireErrorCode::InvalidInput, message))?;
    Ok(kv_root(global_store_dir, extension_id)?.join(format!("{key}.json")))
}

async fn get_value(
    request: HostStorageGetRequest,
    ctx: &InvokeContext,
    global_store_dir: Option<&Path>,
    write_gates: &SessionStateWriteGates,
) -> Result<HostStorageGetOutput, ErrorPayload> {
    let key = request.key;
    let path = key_path(global_store_dir, &ctx.extension_id, &key)?;
    let guard = write_gates.lock(&path).await;
    let value = run_blocking_io(move || {
        let _guard = guard;
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(error)),
        };
        let mut bytes = Vec::new();
        file.take((HOST_STORAGE_VALUE_MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if bytes.len() > HOST_STORAGE_VALUE_MAX_BYTES {
            return Err(ErrorPayload::new(
                WireErrorCode::StateTooLarge,
                format!("stored value exceeds {HOST_STORAGE_VALUE_MAX_BYTES} bytes"),
            ));
        }
        serde_json::from_slice::<Value>(&bytes)
            .map(Some)
            .map_err(|error| {
                ErrorPayload::new(
                    WireErrorCode::IoError,
                    format!("corrupt stored value for key `{key}`: {error}"),
                )
            })
    })
    .await?;
    Ok(HostStorageGetOutput { value })
}

async fn set_value(
    request: HostStorageSetRequest,
    ctx: &InvokeContext,
    global_store_dir: Option<&Path>,
    write_gates: &SessionStateWriteGates,
) -> Result<Acknowledgement, ErrorPayload> {
    let serialized = serde_json::to_string(&request.value).map_err(|error| {
        ErrorPayload::new(
            WireErrorCode::SerializationFailed,
            format!("failed to serialize storage value: {error}"),
        )
    })?;
    if serialized.len() > HOST_STORAGE_VALUE_MAX_BYTES {
        return Err(ErrorPayload::new(
            WireErrorCode::StateTooLarge,
            format!("storage value exceeds {HOST_STORAGE_VALUE_MAX_BYTES} bytes"),
        ));
    }
    let path = key_path(global_store_dir, &ctx.extension_id, &request.key)?;
    let guard = write_gates.lock(&path).await;
    run_blocking_io_to_completion(ctx.tasks.as_ref(), "plugin-storage-set", move || {
        let _guard = guard;
        write_file_atomic(&path, &serialized).map_err(io_error)
    })
    .await?;
    Ok(acknowledgement())
}

async fn delete_value(
    request: HostStorageDeleteRequest,
    ctx: &InvokeContext,
    global_store_dir: Option<&Path>,
    write_gates: &SessionStateWriteGates,
) -> Result<HostStorageDeleteOutput, ErrorPayload> {
    let path = key_path(global_store_dir, &ctx.extension_id, &request.key)?;
    let guard = write_gates.lock(&path).await;
    let deleted =
        run_blocking_io_to_completion(ctx.tasks.as_ref(), "plugin-storage-delete", move || {
            let _guard = guard;
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
                Err(error) => Err(io_error(error)),
            }
        })
        .await?;
    Ok(HostStorageDeleteOutput { deleted })
}

async fn list_keys(
    request: HostStorageListRequest,
    ctx: &InvokeContext,
    global_store_dir: Option<&Path>,
) -> Result<HostStorageListOutput, ErrorPayload> {
    if let Some(prefix) = request.prefix.as_deref()
        && prefix.contains(['/', '\\', '\0'])
    {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "storage prefix must not contain path separators or NUL bytes",
        ));
    }
    let kv_dir = kv_root(global_store_dir, &ctx.extension_id)?;
    let prefix = request.prefix;
    let keys = run_blocking_io(move || {
        let entries = match std::fs::read_dir(&kv_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_error(error)),
        };
        let mut keys = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(key) = name.strip_suffix(".json") else {
                continue;
            };
            if validate_storage_key(key).is_err() {
                continue;
            }
            if prefix
                .as_deref()
                .is_some_and(|prefix| !key.starts_with(prefix))
            {
                continue;
            }
            keys.push(key.to_owned());
        }
        keys.sort();
        Ok(keys)
    })
    .await?;
    Ok(HostStorageListOutput { keys })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use astrcode_extension_sdk::extension::internal::extension_tasks;
    use serde_json::json;

    use super::*;

    fn ctx(extension_id: &str) -> InvokeContext {
        InvokeContext {
            extension_id: extension_id.into(),
            tasks: Some(extension_tasks("storage-test")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn storage_crud_list_and_extension_isolation_work_end_to_end() {
        let store_dir = tempfile::tempdir().unwrap();
        let gates = SessionStateWriteGates::default();
        let alpha = ctx("alpha-ext");
        let beta = ctx("beta-ext");

        assert_eq!(
            get_value(
                HostStorageGetRequest {
                    key: "prefs".into(),
                },
                &alpha,
                Some(store_dir.path()),
                &gates,
            )
            .await
            .unwrap()
            .value,
            None
        );

        set_value(
            HostStorageSetRequest {
                key: "prefs.theme".into(),
                value: json!({ "dark": true }),
            },
            &alpha,
            Some(store_dir.path()),
            &gates,
        )
        .await
        .unwrap();
        set_value(
            HostStorageSetRequest {
                key: "prefs.lang".into(),
                value: json!("zh-CN"),
            },
            &alpha,
            Some(store_dir.path()),
            &gates,
        )
        .await
        .unwrap();
        set_value(
            HostStorageSetRequest {
                key: "prefs.theme".into(),
                value: json!({ "dark": false }),
            },
            &beta,
            Some(store_dir.path()),
            &gates,
        )
        .await
        .unwrap();

        assert_eq!(
            get_value(
                HostStorageGetRequest {
                    key: "prefs.theme".into(),
                },
                &alpha,
                Some(store_dir.path()),
                &gates,
            )
            .await
            .unwrap()
            .value,
            Some(json!({ "dark": true }))
        );
        assert_eq!(
            get_value(
                HostStorageGetRequest {
                    key: "prefs.theme".into(),
                },
                &beta,
                Some(store_dir.path()),
                &gates,
            )
            .await
            .unwrap()
            .value,
            Some(json!({ "dark": false }))
        );

        assert_eq!(
            list_keys(
                HostStorageListRequest { prefix: None },
                &alpha,
                Some(store_dir.path()),
            )
            .await
            .unwrap()
            .keys,
            vec!["prefs.lang", "prefs.theme"]
        );
        assert_eq!(
            list_keys(
                HostStorageListRequest {
                    prefix: Some("prefs.t".into()),
                },
                &alpha,
                Some(store_dir.path()),
            )
            .await
            .unwrap()
            .keys,
            vec!["prefs.theme"]
        );

        assert!(
            delete_value(
                HostStorageDeleteRequest {
                    key: "prefs.theme".into(),
                },
                &alpha,
                Some(store_dir.path()),
                &gates,
            )
            .await
            .unwrap()
            .deleted
        );
        assert!(
            !delete_value(
                HostStorageDeleteRequest {
                    key: "prefs.theme".into(),
                },
                &alpha,
                Some(store_dir.path()),
                &gates,
            )
            .await
            .unwrap()
            .deleted
        );
        assert_eq!(
            get_value(
                HostStorageGetRequest {
                    key: "prefs.theme".into(),
                },
                &alpha,
                Some(store_dir.path()),
                &gates,
            )
            .await
            .unwrap()
            .value,
            None
        );
        assert_eq!(
            get_value(
                HostStorageGetRequest {
                    key: "prefs.theme".into(),
                },
                &beta,
                Some(store_dir.path()),
                &gates,
            )
            .await
            .unwrap()
            .value,
            Some(json!({ "dark": false }))
        );
    }

    #[tokio::test]
    async fn storage_rejects_invalid_keys_unsafe_extension_ids_and_oversized_values() {
        let store_dir = tempfile::tempdir().unwrap();
        let gates = SessionStateWriteGates::default();
        let valid_ctx = ctx("valid-ext");

        let bad_key = delete_value(
            HostStorageDeleteRequest {
                key: "../escape".into(),
            },
            &valid_ctx,
            Some(store_dir.path()),
            &gates,
        )
        .await
        .unwrap_err();
        assert_eq!(bad_key.code_enum(), Some(WireErrorCode::InvalidInput));

        let bad_ext = ctx("../escape");
        let err = get_value(
            HostStorageGetRequest { key: "k".into() },
            &bad_ext,
            Some(store_dir.path()),
            &gates,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code_enum(), Some(WireErrorCode::InvalidInput));

        let huge = "a".repeat(HOST_STORAGE_VALUE_MAX_BYTES + 1);
        let too_large = set_value(
            HostStorageSetRequest {
                key: "big".into(),
                value: Value::String(huge),
            },
            &valid_ctx,
            Some(store_dir.path()),
            &gates,
        )
        .await
        .unwrap_err();
        assert_eq!(too_large.code_enum(), Some(WireErrorCode::StateTooLarge));
    }

    #[tokio::test]
    async fn storage_serializes_concurrent_writes_to_same_key() {
        let store_dir = tempfile::tempdir().unwrap();
        let gates = Arc::new(SessionStateWriteGates::default());
        let shared_ctx = Arc::new(ctx("concurrent-ext"));
        let dir = Arc::new(store_dir.path().to_path_buf());

        let mut handles = Vec::new();
        for idx in 0..8 {
            let gates = Arc::clone(&gates);
            let c = Arc::clone(&shared_ctx);
            let dir = Arc::clone(&dir);
            handles.push(tokio::spawn(async move {
                set_value(
                    HostStorageSetRequest {
                        key: "counter".into(),
                        value: json!({ "idx": idx }),
                    },
                    &c,
                    Some(dir.as_path()),
                    &gates,
                )
                .await
                .unwrap();
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        let read_back = get_value(
            HostStorageGetRequest {
                key: "counter".into(),
            },
            &shared_ctx,
            Some(store_dir.path()),
            &gates,
        )
        .await
        .unwrap()
        .value
        .expect("value written");
        assert!(read_back["idx"].as_u64().is_some());
    }
}
