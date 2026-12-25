// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright The Lance Authors

//! Tests that compile and run actual C and C++ programs against the lance-c library.
//!
//! These tests:
//! 1. Create a test dataset on disk
//! 2. Build the lance-c shared library
//! 3. Compile C/C++ test programs linking against it
//! 4. Run the compiled binaries with the dataset path
//!
//! This validates that lance.h and lance.hpp are valid C/C++ and that
//! the API works end-to-end from a real C/C++ caller.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use arrow_array::builder::{ListBuilder, StringBuilder};
use arrow_array::types::Int32Type;
use arrow_array::{
    BinaryArray, DictionaryArray, FixedSizeListArray, Float32Array, Int32Array, Int64Array,
    RecordBatch, StringArray, StructArray, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Fields, Schema};
use lance::Dataset;
use lance::dataset::{WriteMode, WriteParams};
use lance_file::version::LanceFileVersion;

use common::{create_config_base_files_fixture, create_rtree_geometry_fixture};
use std::ffi::CString;

#[path = "support/c_text.rs"]
mod c_text;

#[path = "support/abi_layout.rs"]
mod abi_layout;

#[path = "support/c_toolchain.rs"]
mod c_toolchain;

#[path = "support/header_signatures.rs"]
mod header_signatures;

#[path = "support/local_uri.rs"]
mod local_uri;

#[path = "support/substrait_aggregate.rs"]
mod substrait_aggregate;

use substrait_aggregate::{AggregateKind, aggregate_plan};

/// Run `cargo rustc --lib --crate-type <crate_type>` with test-injected Cargo
/// variables stripped so nested builds reuse fingerprints cleanly.
fn build_lance_c_crate_type(crate_type: &str) -> (PathBuf, PathBuf) {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cargo_bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());

    // `cargo test` injects package and build-script variables (`OUT_DIR`,
    // `CARGO_PKG_*`, `CARGO_MANIFEST_*`, etc.) into the test process.
    // Dependencies like `ring` emit `cargo:rerun-if-env-changed` for those
    // variables, so inheriting them in a nested `cargo rustc` invalidates
    // fingerprints and forces a full dependency rebuild.
    let mut command = Command::new(cargo_bin);
    command
        .args(["rustc", "--lib", "--crate-type", crate_type])
        .current_dir(&manifest_dir);
    for (key, _) in std::env::vars_os() {
        if let Some(name) = key.to_str()
            && (name == "OUT_DIR"
                || name == "CARGO"
                || name == "CARGO_CRATE_NAME"
                || name == "CARGO_BIN_NAME"
                || name == "CARGO_PRIMARY_PACKAGE"
                || name.starts_with("CARGO_MANIFEST_")
                || name.starts_with("CARGO_PKG_"))
        {
            command.env_remove(&key);
        }
    }

    let status = command.status().expect("Failed to run cargo rustc");
    assert!(
        status.success(),
        "cargo rustc --crate-type {crate_type} failed"
    );

    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("target"))
        .join("debug");

    (manifest_dir, target_dir)
}

/// Build the lance-c cdylib once per test binary and return the path to the
/// shared library and include dir. Skipping `staticlib` avoids archiving the
/// multi-gigabyte debug static archive for tests that only link the shared
/// library.
fn build_lance_c() -> (PathBuf, PathBuf) {
    static BUILT: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

    BUILT
        .get_or_init(|| {
            let (manifest_dir, target_dir) = build_lance_c_crate_type("cdylib");

            // Find the shared library.
            let lib_path = if cfg!(target_os = "macos") {
                target_dir.join("liblance_c.dylib")
            } else if cfg!(target_os = "linux") {
                target_dir.join("liblance_c.so")
            } else if cfg!(target_os = "windows") {
                target_dir.join("lance_c.dll")
            } else {
                panic!("Unsupported OS for C/C++ link test");
            };

            assert!(
                lib_path.exists(),
                "Shared library not found at {}",
                lib_path.display()
            );

            if cfg!(target_os = "windows") {
                let import_library = c_toolchain::import_library(&lib_path);
                assert!(
                    import_library.exists(),
                    "MSVC import library not found at {}",
                    import_library.display()
                );
            }

            let include_dir = manifest_dir.join("include");
            (lib_path, include_dir)
        })
        .clone()
}

/// Build the lance-c staticlib once per test binary for tests that link the
/// static archive directly.
#[cfg(target_os = "linux")]
fn build_lance_c_static() -> PathBuf {
    static BUILT_STATIC: OnceLock<PathBuf> = OnceLock::new();

    BUILT_STATIC
        .get_or_init(|| {
            let (_, target_dir) = build_lance_c_crate_type("staticlib");
            let static_library = target_dir.join("liblance_c.a");
            assert!(
                static_library.exists(),
                "Static library not found at {}",
                static_library.display()
            );
            static_library
        })
        .clone()
}

/// Create a test dataset on disk and return (TempDir, path_string).
fn create_test_dataset_on_disk() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join("c_test_ds").to_str().unwrap().to_string();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("name", DataType::Utf8, true),
        Field::new("score", DataType::Int32, true),
        Field::new(
            "embedding",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), 8),
            false,
        ),
    ]));

    let make_batch = |start: i32, names: Vec<&str>| {
        let ids: Vec<i32> = (start..start + names.len() as i32).collect();
        let scores = ids
            .iter()
            .map(|id| {
                if *id == 7 || *id == 16 {
                    None
                } else {
                    Some(id * 10)
                }
            })
            .collect::<Vec<_>>();
        let values = Float32Array::from_iter_values(
            ids.iter()
                .flat_map(|id| (0..8).map(move |component| *id as f32 * 0.1 + component as f32)),
        );
        let vectors = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::Float32, false)),
            8,
            Arc::new(values),
            None,
        )
        .unwrap();
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int32Array::from(ids)),
                Arc::new(StringArray::from(names)),
                Arc::new(Int32Array::from(scores)),
                Arc::new(vectors),
            ],
        )
        .unwrap()
    };
    let first = make_batch(
        1,
        vec![
            "alice", "bob", "carol", "dave", "eve", "frank", "grace", "heidi", "ivan", "judy",
        ],
    );
    let second = make_batch(
        11,
        vec![
            "kate", "leo", "maya", "nick", "olga", "paul", "quinn", "ruth", "sam", "tina",
        ],
    );

    lance_c::runtime::block_on(async {
        Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(first)], schema.clone()),
            &uri,
            None,
        )
        .await
        .unwrap()
        .append(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(second)], schema),
            None,
        )
        .await
        .unwrap();
    });

    (tmp, uri)
}

/// Two-fragment fixture for data overlay consumers. Version 1 holds ids 1-20
/// across ten-row fragments; version 2 deletes id 10. Values are `a = id * 10`
/// and `b = id * 100`, with NULL `a` at ids 7 and 16.
fn create_overlay_dataset_on_disk(name: &str) -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join(name).to_str().unwrap().to_string();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("a", DataType::Int32, true),
        Field::new("b", DataType::Int32, true),
    ]));
    let ids: Vec<i32> = (1..=20).collect();
    let a = ids
        .iter()
        .map(|id| {
            if *id == 7 || *id == 16 {
                None
            } else {
                Some(id * 10)
            }
        })
        .collect::<Vec<_>>();
    let b = ids.iter().map(|id| Some(id * 100)).collect::<Vec<_>>();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from(ids)),
            Arc::new(Int32Array::from(a)),
            Arc::new(Int32Array::from(b)),
        ],
    )
    .unwrap();
    lance_c::runtime::block_on(async {
        let mut dataset = Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(batch)], schema),
            &uri,
            Some(WriteParams {
                max_rows_per_file: 10,
                enable_stable_row_ids: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        dataset.delete("id = 10").await.unwrap();
    });
    (tmp, uri)
}

/// Three-fragment, stable-row-ID fixture with non-contiguous field IDs, nested
/// fields, a dictionary column, and root/field metadata. Arrow export loses
/// these native details, so consumers use it as the native-schema oracle.
fn create_native_schema_fixture(name: &str) -> (tempfile::TempDir, String) {
    use std::collections::HashMap;

    fn field(name: &str, data_type: DataType, nullable: bool, extra: &[(&str, &str)]) -> Field {
        let mut metadata = HashMap::new();
        for (key, value) in extra {
            metadata.insert((*key).to_string(), (*value).to_string());
        }
        Field::new(name, data_type, nullable).with_metadata(metadata)
    }

    fn dictionary_names(keys: &[i32]) -> std::sync::Arc<dyn arrow_array::Array> {
        let values = std::sync::Arc::new(StringArray::from(vec!["alpha", "beta", "gamma"]));
        let keys = Int32Array::from(keys.to_vec());
        std::sync::Arc::new(DictionaryArray::<Int32Type>::try_new(keys, values).unwrap())
    }

    fn tags_list(rows: &[&[&str]]) -> std::sync::Arc<dyn arrow_array::Array> {
        let mut builder = ListBuilder::new(arrow_array::builder::StringBuilder::new());
        for tags in rows {
            for tag in *tags {
                builder.values().append_value(*tag);
            }
            builder.append(true);
        }
        std::sync::Arc::new(builder.finish())
    }

    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join(name).to_str().unwrap().to_string();
    let score = field(
        "score",
        DataType::Int32,
        true,
        &[("fixture_role", "nested-score")],
    );
    let tags = field(
        "tags",
        DataType::List(std::sync::Arc::new(Field::new(
            "item",
            DataType::Utf8,
            true,
        ))),
        true,
        &[("fixture_role", "nested-tags")],
    );
    let profile = field(
        "profile",
        DataType::Struct(Fields::from(vec![score, tags])),
        true,
        &[("fixture_role", "profile")],
    );
    let id = field("id", DataType::Int64, false, &[("fixture_role", "row-id")]);
    let name = field(
        "name",
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
        true,
        &[("fixture_role", "dictionary-name")],
    );
    let drop_me = field("drop_me", DataType::Utf8, true, &[]);
    let mut metadata = HashMap::new();
    metadata.insert("fixture".to_string(), "native-schema".to_string());
    metadata.insert("owner".to_string(), "lance-c".to_string());
    let schema = std::sync::Arc::new(Schema::new_with_metadata(
        vec![id, drop_me, name, profile],
        metadata,
    ));

    let make_batch = |ids: &[i64], name_keys: &[i32]| {
        let names = dictionary_names(name_keys);
        let scores = std::sync::Arc::new(Int32Array::from(
            ids.iter()
                .map(|id| Some(*id as i32 * 10))
                .collect::<Vec<_>>(),
        ));
        let tag_rows: Vec<Vec<&str>> = ids
            .iter()
            .map(|id| vec!["tag-a", if id % 2 == 0 { "even" } else { "odd" }])
            .collect();
        let tag_refs: Vec<&[&str]> = tag_rows.iter().map(|tags| tags.as_slice()).collect();
        let tags = tags_list(&tag_refs);
        let profile_fields = match &schema.field(3).data_type() {
            DataType::Struct(fields) => fields.clone(),
            other => panic!("profile must be a struct, got {other:?}"),
        };
        let profile = std::sync::Arc::new(
            StructArray::try_new(profile_fields, vec![scores, tags], None).unwrap(),
        );
        let drop_me = std::sync::Arc::new(StringArray::from(vec!["drop"; ids.len()]));
        RecordBatch::try_new(
            schema.clone(),
            vec![
                std::sync::Arc::new(Int64Array::from(ids.to_vec())),
                drop_me,
                names,
                profile,
            ],
        )
        .unwrap()
    };

    let first = make_batch(&[1, 2, 3], &[0, 1, 2]);
    let second = make_batch(&[4, 5], &[1, 0]);
    let third = make_batch(&[6, 7, 8, 9], &[2, 2, 0, 1]);
    lance_c::runtime::block_on(async {
        let params = WriteParams {
            enable_stable_row_ids: true,
            ..Default::default()
        };
        let mut dataset = Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(first)], schema.clone()),
            &uri,
            Some(params),
        )
        .await
        .unwrap();
        dataset
            .append(
                arrow::record_batch::RecordBatchIterator::new(vec![Ok(second)], schema.clone()),
                None,
            )
            .await
            .unwrap();
        dataset
            .append(
                arrow::record_batch::RecordBatchIterator::new(vec![Ok(third)], schema),
                None,
            )
            .await
            .unwrap();
        // Dropping `drop_me` leaves a real gap in the surviving field IDs.
        dataset.drop_columns(&["drop_me"]).await.unwrap();
        dataset.delete("id = 2").await.unwrap();
        assert_eq!(dataset.count_rows(None).await.unwrap(), 8);
    });
    (tmp, uri)
}

/// Three-fragment dataset with deterministic vectors and positional text for
/// the focused native-index consumers.
fn create_index_capability_dataset_on_disk(name: &str) -> (tempfile::TempDir, String) {
    const DIM: i32 = 8;
    const ROWS_PER_FRAGMENT: i32 = 64;
    const FRAGMENTS: i32 = 3;

    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join(name).to_str().unwrap().to_string();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, false),
        Field::new("dist_text", DataType::Utf8, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), DIM),
            false,
        ),
    ]));

    lance_c::runtime::block_on(async {
        for fragment in 0..FRAGMENTS {
            let ids = (0..ROWS_PER_FRAGMENT)
                .map(|row| fragment * ROWS_PER_FRAGMENT + row)
                .collect::<Vec<_>>();
            let texts = ids
                .iter()
                .map(|id| {
                    if id % 4 == 0 {
                        format!("alpha beta doc{id}")
                    } else {
                        format!("beta alpha doc{id}")
                    }
                })
                .collect::<Vec<_>>();
            let text_refs = texts.iter().map(String::as_str).collect::<Vec<_>>();
            let dist_text_refs = texts.iter().map(String::as_str).collect::<Vec<_>>();
            let values = ids
                .iter()
                .flat_map(|id| (0..DIM).map(move |component| *id as f32 + component as f32 / 10.0))
                .collect::<Vec<_>>();
            let embeddings = FixedSizeListArray::try_new(
                Arc::new(Field::new("item", DataType::Float32, false)),
                DIM,
                Arc::new(Float32Array::from(values)),
                None,
            )
            .unwrap();
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(Int32Array::from(ids)),
                    Arc::new(StringArray::from(text_refs)),
                    Arc::new(StringArray::from(dist_text_refs)),
                    Arc::new(embeddings),
                ],
            )
            .unwrap();
            let params = WriteParams {
                mode: if fragment == 0 {
                    WriteMode::Create
                } else {
                    WriteMode::Append
                },
                ..Default::default()
            };
            Dataset::write(
                arrow::record_batch::RecordBatchIterator::new(vec![Ok(batch)], schema.clone()),
                &uri,
                Some(params),
            )
            .await
            .unwrap();
        }
    });

    (tmp, uri)
}

/// Create a five-version, four-fragment dataset with one deleted row for
/// maintenance API tests.
fn create_cleanup_dataset_on_disk() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("cleanup_c_test_ds")
        .to_str()
        .unwrap()
        .to_string();
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
    let batch = |start: i32| {
        RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int32Array::from_iter_values(start..start + 4))],
        )
        .unwrap()
    };

    lance_c::runtime::block_on(async {
        let mut dataset = Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(batch(0))], schema.clone()),
            &uri,
            None,
        )
        .await
        .unwrap();
        for start in [4, 8, 12] {
            dataset
                .append(
                    arrow::record_batch::RecordBatchIterator::new(
                        vec![Ok(batch(start))],
                        schema.clone(),
                    ),
                    None,
                )
                .await
                .unwrap();
        }
        dataset.delete("id = 1").await.unwrap();
    });
    (tmp, uri)
}

/// Create a two-fragment dataset with a B-tree index for session cache tests.
fn create_session_cache_dataset_on_disk() -> (tempfile::TempDir, String) {
    let fixture = create_test_dataset_on_disk();
    let uri = CString::new(fixture.1.as_str()).unwrap();
    unsafe {
        let dataset = lance_c::lance_dataset_open(uri.as_ptr(), std::ptr::null(), 0);
        assert!(!dataset.is_null(), "failed to open session cache fixture");
        assert_eq!(lance_c::lance_dataset_fragment_count(dataset), 2);
        let column = c"id";
        let index_name = c"id_idx";
        let rc = lance_c::lance_dataset_create_scalar_index(
            dataset,
            column.as_ptr(),
            index_name.as_ptr(),
            lance_c::LanceScalarIndexType::BTree as i32,
            std::ptr::null(),
            false,
        );
        if rc != 0 {
            let message = lance_c::lance_last_error_message();
            let message = if message.is_null() {
                "unknown error".to_string()
            } else {
                std::ffi::CStr::from_ptr(message)
                    .to_string_lossy()
                    .into_owned()
            };
            panic!("failed to create session cache B-tree index: {message}");
        }
        assert_eq!(lance_c::lance_dataset_index_count(dataset), 1);
        lance_c::lance_dataset_close(dataset);
    }
    fixture
}

/// Create a two-fragment dataset with two independently indexed FTS columns.
fn create_typed_fts_dataset_on_disk() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("typed_fts_c_test_ds")
        .to_str()
        .unwrap()
        .to_string();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("title", DataType::Utf8, false),
        Field::new("body", DataType::Utf8, false),
        Field::new("category", DataType::Utf8, false),
    ]));

    let make_batch =
        |ids: Vec<i32>, titles: Vec<&str>, bodies: Vec<&str>, categories: Vec<&str>| {
            RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(Int32Array::from(ids)),
                    Arc::new(StringArray::from(titles)),
                    Arc::new(StringArray::from(bodies)),
                    Arc::new(StringArray::from(categories)),
                ],
            )
            .unwrap()
        };
    let first = make_batch(
        vec![1, 2, 3, 4],
        vec!["alpha beta", "alpha", "alpha beta", "beta gamma"],
        vec!["gamma rust", "delta rust", "gamma", "alpha"],
        vec!["a", "b", "a", "b"],
    );
    let second = make_batch(
        vec![5, 6, 7, 8, 9, 10],
        vec!["rust rust", "rust", "lance", "delta", "rusty", "bust"],
        vec![
            "lance",
            "rust rust rust",
            "database",
            "alpha",
            "suffix",
            "prefix",
        ],
        vec!["a", "b", "a", "b", "a", "b"],
    );

    lance_c::runtime::block_on(async {
        Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(first)], schema.clone()),
            &uri,
            None,
        )
        .await
        .unwrap()
        .append(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(second)], schema),
            None,
        )
        .await
        .unwrap();
    });

    let uri_c = CString::new(uri.clone()).unwrap();
    let dataset = unsafe { lance_c::lance_dataset_open(uri_c.as_ptr(), std::ptr::null(), 0) };
    assert!(!dataset.is_null(), "failed to open typed FTS dataset");
    let params =
        CString::new(r#"{"base_tokenizer":"simple","language":"English","with_position":true}"#)
            .unwrap();
    for column in ["title", "body"] {
        let column = CString::new(column).unwrap();
        let rc = unsafe {
            lance_c::lance_dataset_create_scalar_index(
                dataset,
                column.as_ptr(),
                std::ptr::null(),
                lance_c::LanceScalarIndexType::Inverted as i32,
                params.as_ptr(),
                false,
            )
        };
        if rc != 0 {
            let message = lance_c::lance_last_error_message();
            let message = if message.is_null() {
                "unknown error".to_string()
            } else {
                unsafe { std::ffi::CStr::from_ptr(message) }
                    .to_string_lossy()
                    .into_owned()
            };
            panic!("failed to create inverted index: {message}");
        }
    }
    unsafe { lance_c::lance_dataset_close(dataset) };

    (tmp, uri)
}

/// Create a two-fragment dataset whose only indexed column is a nullable list
/// of text. Each list element is one FTS document.
fn create_typed_fts_list_dataset_on_disk() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("typed_fts_list_c_test_ds")
        .to_str()
        .unwrap()
        .to_string();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new(
            "tags",
            DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            true,
        ),
    ]));

    let make_batch = |ids: Vec<i32>, lists: &[Option<Vec<Option<&str>>>]| {
        let mut tags = ListBuilder::new(StringBuilder::new());
        for list in lists {
            match list {
                Some(items) => {
                    for item in items {
                        match item {
                            Some(value) => tags.values().append_value(*value),
                            None => tags.values().append_null(),
                        }
                    }
                    tags.append(true);
                }
                None => tags.append(false),
            }
        }
        RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int32Array::from(ids)), Arc::new(tags.finish())],
        )
        .unwrap()
    };
    let first = make_batch(
        vec![1, 2, 3, 4, 5],
        &[
            Some(vec![
                Some("alpha beta"),
                Some("gamma alpha"),
                None,
                Some(""),
                Some("delta"),
            ]),
            Some(vec![Some("alpha"), Some("beta alpha")]),
            None,
            Some(Vec::new()),
            Some(vec![None, None]),
        ],
    );
    let second = make_batch(
        vec![6, 7, 8, 9, 10, 11],
        &[
            Some(vec![Some("!!!"), Some("epsilon")]),
            Some(vec![Some("")]),
            Some(vec![Some("alpha"), Some("alpha")]),
            Some(vec![Some("alpha beta gamma")]),
            Some(vec![Some("zeta"), Some("alpha beta")]),
            Some(vec![Some("beta"), Some("gamma")]),
        ],
    );

    lance_c::runtime::block_on(async {
        Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(first)], schema.clone()),
            &uri,
            None,
        )
        .await
        .unwrap()
        .append(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(second)], schema),
            None,
        )
        .await
        .unwrap();
    });

    let uri_c = CString::new(uri.clone()).unwrap();
    let dataset = unsafe { lance_c::lance_dataset_open(uri_c.as_ptr(), std::ptr::null(), 0) };
    assert!(!dataset.is_null(), "failed to open typed FTS list dataset");
    let params = CString::new(
        r#"{"base_tokenizer":"simple","language":"English","with_position":true,"document_granularity":"list_element"}"#,
    )
    .unwrap();
    let column = CString::new("tags").unwrap();
    let rc = unsafe {
        lance_c::lance_dataset_create_scalar_index(
            dataset,
            column.as_ptr(),
            std::ptr::null(),
            lance_c::LanceScalarIndexType::Inverted as i32,
            params.as_ptr(),
            false,
        )
    };
    if rc != 0 {
        let message = lance_c::lance_last_error_message();
        let message = if message.is_null() {
            "unknown error".to_string()
        } else {
            unsafe { std::ffi::CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        panic!("failed to create list-element inverted index: {message}");
    }
    unsafe { lance_c::lance_dataset_close(dataset) };

    (tmp, uri)
}

/// Return the `_rowid` of one dataset row for row-address allowlist tests.
fn typed_fts_row_id(uri: &str, target: i32) -> u64 {
    use futures::TryStreamExt;

    lance_c::runtime::block_on(async {
        let dataset = Dataset::open(uri).await.unwrap();
        let mut scanner = dataset.scan();
        scanner.with_row_id();
        let mut stream = scanner.try_into_stream().await.unwrap();
        while let Some(batch) = stream.try_next().await.unwrap() {
            let ids = batch
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap();
            let row_ids = batch
                .column_by_name("_rowid")
                .unwrap()
                .as_any()
                .downcast_ref::<UInt64Array>()
                .unwrap();
            for row in 0..batch.num_rows() {
                if ids.value(row) == target {
                    return row_ids.value(row);
                }
            }
        }
        panic!("row id {target} not found in {uri}");
    })
}

/// Schema of the two-fragment scanner-ordering fixture.
fn ordering_dataset_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("category", DataType::Utf8, true),
        Field::new("rank", DataType::Int32, true),
    ]))
}

/// Create a two-fragment dataset for scanner ordering tests.
fn create_ordering_dataset_on_disk() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join("ordering_ds").to_str().unwrap().to_string();
    let schema = ordering_dataset_schema();
    let make_batch = |ids: Vec<i32>, groups: &[Option<&str>], ranks: &[Option<i32>]| {
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int32Array::from(ids)),
                Arc::new(StringArray::from(groups.to_vec())),
                Arc::new(Int32Array::from(ranks.to_vec())),
            ],
        )
        .unwrap()
    };

    lance_c::runtime::block_on(async {
        let first = make_batch(
            vec![0, 1, 2, 3, 4, 5],
            &[
                Some("b"),
                Some("b"),
                Some("a"),
                Some("a"),
                Some("b"),
                Some("a"),
            ],
            &[Some(2), None, Some(1), Some(1), Some(2), None],
        );
        Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(first)], schema.clone()),
            &uri,
            None,
        )
        .await
        .unwrap();
        let second = make_batch(
            vec![6, 7, 8, 9, 10, 11],
            &[Some("b"), Some("a"), None, Some("b"), Some("a"), None],
            &[Some(2), Some(1), Some(3), None, Some(1), Some(2)],
        );
        let mut dataset = Dataset::open(&uri).await.unwrap();
        dataset
            .append(
                arrow::record_batch::RecordBatchIterator::new(vec![Ok(second)], schema.clone()),
                None,
            )
            .await
            .unwrap();
    });

    (tmp, uri)
}

/// Create a three-version, two-fragment dataset with nested schema and one
/// deleted row in each fragment. Version 2 is the multi-fragment state before
/// deletion; version 3 adds the deletion files.
fn create_fragment_dataset_on_disk(enable_stable_row_ids: bool) -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join("fragment_ds").to_str().unwrap().to_string();

    let profile_fields = Fields::from(vec![
        Field::new("name", DataType::Utf8, true),
        Field::new("score", DataType::Float32, true),
    ]);
    let mut json_metadata = std::collections::HashMap::new();
    json_metadata.insert("ARROW:extension:name".to_string(), "arrow.json".to_string());
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("profile", DataType::Struct(profile_fields.clone()), true),
        Field::new("meta", DataType::Utf8, true).with_metadata(json_metadata),
    ]));

    let make_batch = |ids: Vec<i32>,
                      names: Vec<Option<&str>>,
                      scores: Vec<Option<f32>>,
                      meta: Vec<Option<&str>>| {
        let profiles = StructArray::new(
            profile_fields.clone(),
            vec![
                Arc::new(StringArray::from(names)),
                Arc::new(Float32Array::from(scores)),
            ],
            None,
        );
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int32Array::from(ids)),
                Arc::new(profiles),
                Arc::new(StringArray::from(meta)),
            ],
        )
        .unwrap()
    };

    lance_c::runtime::block_on(async {
        let first = make_batch(
            vec![0, 1, 2, 3],
            vec![Some("a"), Some("b"), None, Some("d")],
            vec![Some(1.0), Some(2.0), Some(3.5), None],
            vec![
                Some(r#"{"v":0}"#),
                Some(r#"{"v":1}"#),
                None,
                Some(r#"{"v":3}"#),
            ],
        );
        Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(first)], schema.clone()),
            &uri,
            Some(WriteParams {
                enable_stable_row_ids,
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let second = make_batch(
            vec![10, 11, 12, 13],
            vec![Some("j"), None, Some("l"), Some("m")],
            vec![Some(10.0), Some(11.0), None, Some(13.0)],
            vec![
                Some(r#"{"v":10}"#),
                None,
                Some(r#"{"v":12}"#),
                Some(r#"{"v":13}"#),
            ],
        );
        let mut dataset = Dataset::open(&uri).await.unwrap();
        dataset
            .append(
                arrow::record_batch::RecordBatchIterator::new(vec![Ok(second)], schema.clone()),
                None,
            )
            .await
            .unwrap();
        dataset.delete("id IN (1, 12)").await.unwrap();
    });

    (tmp, uri)
}

/// Create the three-fragment mutation fixture used by C and C++ publication
/// callers. The dataset has stable row IDs, nested field metadata, a removed
/// column that leaves an ID gap, and one deleted row in the first and third
/// fragments.
fn create_fragment_mutation_dataset_on_disk(name: &str) -> (tempfile::TempDir, String) {
    use std::collections::HashMap;

    fn metadata(key: &str, value: &str) -> HashMap<String, String> {
        HashMap::from([(key.to_owned(), value.to_owned())])
    }

    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join(name).to_str().unwrap().to_owned();
    let profile_fields = Fields::from(vec![
        Field::new("score", DataType::Int32, true).with_metadata(metadata("nested", "score")),
        Field::new("tag", DataType::Utf8, true),
    ]);
    let schema = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("id", DataType::Int64, false).with_metadata(metadata("role", "id")),
            Field::new("value", DataType::Int32, true).with_metadata(metadata("role", "value")),
            Field::new("stale", DataType::Utf8, true),
            Field::new("profile", DataType::Struct(profile_fields.clone()), true)
                .with_metadata(metadata("role", "nested")),
        ],
        metadata("fixture", "fragment-mutation"),
    ));

    let make_batch = |ids: &[i64]| {
        let values = ids
            .iter()
            .map(|id| Some(*id as i32 * 10))
            .collect::<Vec<_>>();
        let scores = Arc::new(Int32Array::from(
            ids.iter()
                .map(|id| Some(*id as i32 * 100))
                .collect::<Vec<_>>(),
        ));
        let tags = Arc::new(StringArray::from(
            ids.iter().map(|id| format!("tag-{id}")).collect::<Vec<_>>(),
        ));
        let profile = Arc::new(StructArray::new(
            profile_fields.clone(),
            vec![scores, tags],
            None,
        ));
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(ids.to_vec())),
                Arc::new(Int32Array::from(values)),
                Arc::new(StringArray::from(vec!["stale"; ids.len()])),
                profile,
            ],
        )
        .unwrap()
    };

    lance_c::runtime::block_on(async {
        let mut dataset = Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(
                vec![Ok(make_batch(&[1, 2, 3, 4]))],
                schema.clone(),
            ),
            &uri,
            Some(WriteParams {
                mode: WriteMode::Create,
                max_rows_per_file: 4,
                enable_stable_row_ids: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        for ids in [[5_i64, 6, 7, 8], [9, 10, 11, 12]] {
            dataset
                .append(
                    arrow::record_batch::RecordBatchIterator::new(
                        vec![Ok(make_batch(&ids))],
                        schema.clone(),
                    ),
                    None,
                )
                .await
                .unwrap();
        }
        dataset.drop_columns(&["stale"]).await.unwrap();
        assert_eq!(
            dataset
                .delete("id IN (2, 10)")
                .await
                .unwrap()
                .num_deleted_rows,
            2
        );
        assert_eq!(dataset.version().version, 5);
        assert_eq!(dataset.get_fragments().len(), 3);
    });
    (tmp, uri)
}

/// Create a two-fragment Blob v2 dataset on disk and return (TempDir, path_string).
///
/// Each fragment has five rows: blobs of 8, 128 and 1024 bytes (inline, packed
/// and dedicated under the 16 / 256 thresholds), an empty blob and a null,
/// next to `id` and a plain `raw` binary column. Payload byte `i` is
/// `(i * 7 + 3) as u8`.
fn create_blob_dataset_on_disk() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp.path().join("blob_ds").to_str().unwrap().to_string();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::UInt32, false),
        lance::blob_field_with_options(
            "blob",
            true,
            lance::BlobFieldOptions {
                inline_size_threshold: Some(16),
                dedicated_size_threshold: std::num::NonZeroUsize::new(256),
            },
        ),
        Field::new("raw", DataType::Binary, true),
    ]));

    let make_batch = |first_id: u32| {
        let mut blobs = lance::BlobArrayBuilder::new(5);
        for len in [8usize, 128, 1024] {
            let payload: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
            blobs.push_bytes(payload).unwrap();
        }
        blobs.push_empty().unwrap();
        blobs.push_null().unwrap();

        let ids: Vec<u32> = (first_id..first_id + 5).collect();
        // The plain binary column is null in the same row as the blob column.
        let raw = BinaryArray::from_iter((0..5).map(|row| (row < 4).then_some(&b"raw"[..])));
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt32Array::from(ids)),
                blobs.finish().unwrap(),
                Arc::new(raw),
            ],
        )
        .unwrap()
    };

    lance_c::runtime::block_on(async {
        for (first_id, mode) in [(0u32, WriteMode::Create), (100u32, WriteMode::Append)] {
            let params = WriteParams {
                mode,
                // Blob v2 is a 2.2 storage feature.
                data_storage_version: Some(LanceFileVersion::V2_2),
                ..Default::default()
            };
            Dataset::write(
                arrow::record_batch::RecordBatchIterator::new(
                    vec![Ok(make_batch(first_id))],
                    schema.clone(),
                ),
                &uri,
                Some(params),
            )
            .await
            .unwrap();
        }
    });

    (tmp, uri)
}

/// Create a Blob v2 dataset with three fragments for publication tests.
///
/// The first fragment has three rows (`old-packed-0`, a null and an empty
/// blob), the second has two rows that are later replaced by dedicated
/// sidecars, and the third has two rows that stay untouched. Stable row IDs
/// and V2.2 make the C and C++ callers replace base data files in place and
/// verify that row IDs survive the replacement.
fn create_blob_publication_dataset_on_disk() -> (tempfile::TempDir, String) {
    use lance::BlobArrayBuilder;

    enum BlobValue {
        Bytes(&'static [u8]),
        Empty,
        Null,
    }

    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("blob_publication_ds")
        .to_str()
        .unwrap()
        .to_string();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::UInt32, false),
        lance::blob_field_with_options(
            "blob",
            true,
            lance::BlobFieldOptions {
                inline_size_threshold: Some(16),
                dedicated_size_threshold: std::num::NonZeroUsize::new(256),
            },
        ),
    ]));

    let fragments: Vec<Vec<(u32, BlobValue)>> = vec![
        vec![
            (0, BlobValue::Bytes(b"old-packed-0")),
            (1, BlobValue::Null),
            (2, BlobValue::Empty),
        ],
        vec![
            (3, BlobValue::Bytes(b"old-dedicated-3")),
            (4, BlobValue::Bytes(b"old-dedicated-4")),
        ],
        vec![
            (5, BlobValue::Bytes(b"keep-c5")),
            (6, BlobValue::Bytes(b"keep-c6")),
        ],
    ];

    lance_c::runtime::block_on(async {
        for (index, rows) in fragments.iter().enumerate() {
            let mut blobs = BlobArrayBuilder::new(rows.len());
            let mut ids = Vec::with_capacity(rows.len());
            for (id, value) in rows {
                ids.push(*id);
                match value {
                    BlobValue::Bytes(bytes) => blobs.push_bytes(*bytes).unwrap(),
                    BlobValue::Empty => blobs.push_empty().unwrap(),
                    BlobValue::Null => blobs.push_null().unwrap(),
                }
            }

            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![Arc::new(UInt32Array::from(ids)), blobs.finish().unwrap()],
            )
            .unwrap();
            let params = WriteParams {
                mode: if index == 0 {
                    WriteMode::Create
                } else {
                    WriteMode::Append
                },
                data_storage_version: Some(LanceFileVersion::V2_2),
                enable_stable_row_ids: true,
                ..Default::default()
            };
            Dataset::write(
                arrow::record_batch::RecordBatchIterator::new(vec![Ok(batch)], schema.clone()),
                &uri,
                Some(params),
            )
            .await
            .unwrap();
        }
    });

    (tmp, uri)
}

/// Compile a C source file, linking against lance-c.
fn compile_c_test(source: &Path, output: &Path, include_dir: &Path, lib_path: &Path) -> bool {
    compile_and_link(
        c_toolchain::Language::C,
        &[source],
        &[include_dir],
        output,
        lib_path,
    )
}

/// Compile C++ translation units together, linking against lance-c.
fn compile_cpp_test(sources: &[&Path], output: &Path, include_dir: &Path, lib_path: &Path) -> bool {
    compile_and_link(
        c_toolchain::Language::Cpp,
        sources,
        &[include_dir],
        output,
        lib_path,
    )
}

/// Compile a C header-only consumer without linking it.
fn compile_c_header_test(source: &Path, include_dirs: &[&Path]) -> bool {
    compile_without_linking(c_toolchain::Language::C, source, include_dirs)
}

/// Compile a C++ header-only consumer without linking it.
fn compile_cpp_header_test(source: &Path, include_dirs: &[&Path]) -> bool {
    compile_without_linking(c_toolchain::Language::Cpp, source, include_dirs)
}

/// Compile and link a consumer against the lance-c build tree, then place the
/// shared library where the platform loader finds it.
fn compile_and_link(
    language: c_toolchain::Language,
    sources: &[&Path],
    include_dirs: &[&Path],
    output: &Path,
    lib_path: &Path,
) -> bool {
    let compiled = c_toolchain::compile(&c_toolchain::Compilation {
        language,
        sources,
        includes: include_dirs,
        output: Some(output),
        shared_library: Some(lib_path),
        deny_warnings: false,
    });
    if compiled {
        c_toolchain::install_runtime_library(output, lib_path);
    }
    compiled
}

/// Syntax-check a header-only consumer without writing a binary.
fn compile_without_linking(
    language: c_toolchain::Language,
    source: &Path,
    include_dirs: &[&Path],
) -> bool {
    c_toolchain::compile(&c_toolchain::Compilation {
        language,
        sources: &[source],
        includes: include_dirs,
        output: None,
        shared_library: None,
        deny_warnings: false,
    })
}

/// Compile a header-only consumer with extra compiler arguments and return
/// whether it succeeded together with its stderr diagnostics.
fn compile_header_with_args(
    compiler: &str,
    std_flag: &str,
    extra_args: &[&str],
    source: &Path,
    include_dirs: &[&Path],
) -> (bool, String) {
    let output = Command::new(compiler)
        .args([std_flag, "-Wall", "-Wextra", "-fsyntax-only"])
        .args(extra_args)
        .arg(source)
        .args(
            include_dirs
                .iter()
                .map(|dir| format!("-I{}", dir.display())),
        )
        .output()
        .expect("C and C++ compilers are required for this ignored test");

    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Run a compiled test binary with the source dataset URI, a destination URI
/// for the write test and its `file://` form, the Blob v2 and ordering
/// datasets, the indexed session cache dataset, separate non-stable/stable
/// fragment-deletion datasets, the cleanup and RTree geometry fixtures, the
/// aggregate plan and Substrait filter expression, and the config/base/file
/// fixture. The destination path must not pre-exist.
#[allow(clippy::too_many_arguments)]
fn run_test_binary(
    binary: &Path,
    dataset_uri: &str,
    write_uri: &str,
    blob_uri: &str,
    ordering_uri: &str,
    session_uri: &str,
    fragment_uri: &str,
    fragment_read_uri: &str,
    cleanup_uri: &str,
    rtree_geometry_uri: &str,
    aggregate_plan_path: &Path,
    substrait_filter_path: &Path,
    config_base_files: &common::ConfigBaseFilesFixture,
) {
    let write_file_uri = local_uri::file_uri(Path::new(write_uri));
    let output = Command::new(binary)
        .arg(dataset_uri)
        .arg(write_uri)
        .arg(blob_uri)
        .arg(ordering_uri)
        .arg(session_uri)
        .arg(fragment_uri)
        .arg(fragment_read_uri)
        .arg(cleanup_uri)
        .arg(rtree_geometry_uri)
        .arg(aggregate_plan_path)
        .arg(&config_base_files.uri)
        .arg(&config_base_files.alternate_base_uri)
        .arg(&write_file_uri)
        .arg(substrait_filter_path)
        .output()
        .unwrap_or_else(|e| panic!("Failed to run {}: {e}", binary.display()));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    println!("--- stdout ---\n{stdout}");
    if !stderr.is_empty() {
        eprintln!("--- stderr ---\n{stderr}");
    }

    assert!(
        output.status.success(),
        "Test binary {} failed with exit status {}\nstdout: {}\nstderr: {}",
        binary.display(),
        describe_exit_status(output.status),
        stdout,
        stderr
    );
}

/// Describe a child exit status so a Windows fail-fast code is readable.
///
/// Windows reports large exception codes such as `0xC0000409` as negative
/// `i32` values, which read as `-1073740791` without the hexadecimal form.
fn describe_exit_status(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) if code < 0 => format!("{code} (0x{:08X})", code as u32),
        Some(code) => code.to_string(),
        None => "terminated by signal".to_string(),
    }
}

/// Write a serialized Substrait `ExtendedExpression` selecting `id > 3`
/// against the scanner-ordering fixture schema.
fn write_substrait_filter_expression(directory: &Path) -> PathBuf {
    use datafusion::logical_expr::{col, lit};
    use datafusion::prelude::SessionContext;
    use lance_datafusion::substrait::encode_substrait;

    let expression = col("id").gt(lit(3i32));
    let state = SessionContext::new().state();
    let bytes = encode_substrait(expression, ordering_dataset_schema(), &state).unwrap();
    let path = directory.join("ordering-filter.expression");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn write_ordering_aggregate_plan(directory: &Path) -> PathBuf {
    let path = directory.join("ordering-aggregate.plan");
    let bytes = aggregate_plan(
        &[],
        &[
            AggregateKind::CountStar,
            AggregateKind::Sum(0),
            AggregateKind::Sum(2),
            AggregateKind::Min(0),
            AggregateKind::Max(0),
        ],
        &["rows", "id_sum", "rank_sum", "min_id", "max_id"],
    );
    std::fs::write(&path, bytes).unwrap();
    path
}

fn run_test_binary_with_dataset(binary: &Path, dataset_uri: &str) {
    let output = Command::new(binary)
        .arg(dataset_uri)
        .output()
        .unwrap_or_else(|e| panic!("Failed to run {}: {e}", binary.display()));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    println!("--- stdout ---\n{stdout}");
    if !stderr.is_empty() {
        eprintln!("--- stderr ---\n{stderr}");
    }

    assert!(
        output.status.success(),
        "Test binary {} failed with exit status {}\nstdout: {}\nstderr: {}",
        binary.display(),
        describe_exit_status(output.status),
        stdout,
        stderr
    );
}

fn run_test_binary_with_args(binary: &Path, args: &[&str]) {
    let output = Command::new(binary)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("Failed to run {}: {e}", binary.display()));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("--- stdout ---\n{stdout}");
    if !stderr.is_empty() {
        eprintln!("--- stderr ---\n{stderr}");
    }
    assert!(
        output.status.success(),
        "Test binary {} failed with exit status {}\nstdout: {}\nstderr: {}",
        binary.display(),
        describe_exit_status(output.status),
        stdout,
        stderr
    );
}

fn run_test_binary_with_two_args(binary: &Path, first: &str, second: &str) {
    run_test_binary_with_args(binary, &[first, second]);
}

#[test]
#[ignore = "requires C compiler (cc); run with: cargo test -p lance-c -- --ignored test_c_compilation"]
fn test_c_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let (tmp, dataset_uri) = create_test_dataset_on_disk();
    let write_uri = tmp.path().join("c_write_ds").to_str().unwrap().to_string();
    let (_blob_tmp, blob_uri) = create_blob_dataset_on_disk();
    let (_ordering_tmp, ordering_uri) = create_ordering_dataset_on_disk();
    let (_session_tmp, session_uri) = create_session_cache_dataset_on_disk();
    let (_fragment_tmp, fragment_uri) = create_fragment_dataset_on_disk(false);
    let (_fragment_read_tmp, fragment_read_uri) = create_fragment_dataset_on_disk(true);
    let (_cleanup_tmp, cleanup_uri) = create_cleanup_dataset_on_disk();
    let rtree_geometry = create_rtree_geometry_fixture();
    let config_base_files = create_config_base_files_fixture();
    let build_dir = tempfile::tempdir().unwrap();

    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp")
        .join("test_c_api.c");
    let binary = c_toolchain::executable_path(build_dir.path(), "test_c_api");

    assert!(
        compile_c_test(&source, &binary, &include_dir, &lib_path),
        "C test compilation failed"
    );
    let aggregate_plan_path = write_ordering_aggregate_plan(build_dir.path());
    let substrait_filter_path = write_substrait_filter_expression(build_dir.path());

    run_test_binary(
        &binary,
        &dataset_uri,
        &write_uri,
        &blob_uri,
        &ordering_uri,
        &session_uri,
        &fragment_uri,
        &fragment_read_uri,
        &cleanup_uri,
        &rtree_geometry.uri,
        &aggregate_plan_path,
        &substrait_filter_path,
        &config_base_files,
    );
}

#[test]
#[ignore = "requires C++ compiler (c++); run with: cargo test -p lance-c -- --ignored test_cpp_compilation"]
fn test_cpp_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let (tmp, dataset_uri) = create_test_dataset_on_disk();
    let write_uri = tmp
        .path()
        .join("cpp_write_ds")
        .to_str()
        .unwrap()
        .to_string();
    let (_blob_tmp, blob_uri) = create_blob_dataset_on_disk();
    let (_ordering_tmp, ordering_uri) = create_ordering_dataset_on_disk();
    let (_session_tmp, session_uri) = create_session_cache_dataset_on_disk();
    let (_fragment_tmp, fragment_uri) = create_fragment_dataset_on_disk(false);
    let (_fragment_read_tmp, fragment_read_uri) = create_fragment_dataset_on_disk(true);
    let (_cleanup_tmp, cleanup_uri) = create_cleanup_dataset_on_disk();
    let rtree_geometry = create_rtree_geometry_fixture();
    let config_base_files = create_config_base_files_fixture();
    let build_dir = tempfile::tempdir().unwrap();

    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp")
        .join("test_cpp_api.cpp");
    let binary = c_toolchain::executable_path(build_dir.path(), "test_cpp_api");

    assert!(
        compile_cpp_test(&[&source], &binary, &include_dir, &lib_path),
        "C++ test compilation failed"
    );
    let aggregate_plan_path = write_ordering_aggregate_plan(build_dir.path());
    let substrait_filter_path = write_substrait_filter_expression(build_dir.path());

    run_test_binary(
        &binary,
        &dataset_uri,
        &write_uri,
        &blob_uri,
        &ordering_uri,
        &session_uri,
        &fragment_uri,
        &fragment_read_uri,
        &cleanup_uri,
        &rtree_geometry.uri,
        &aggregate_plan_path,
        &substrait_filter_path,
        &config_base_files,
    );
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_typed_fts_native_compilation_and_execution"]
fn test_typed_fts_native_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let (_tmp, dataset_uri) = create_typed_fts_dataset_on_disk();
    let (_list_tmp, list_dataset_uri) = create_typed_fts_list_dataset_on_disk();
    let list_row_id = typed_fts_row_id(&list_dataset_uri, 1).to_string();
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let c_source = tests_dir.join("test_fts_query.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_fts_query_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C FTS test compilation failed"
    );
    run_test_binary_with_args(&c_binary, &[&dataset_uri, &list_dataset_uri, &list_row_id]);

    let cpp_source = tests_dir.join("test_fts_query.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_fts_query_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "C++ FTS test compilation failed"
    );
    run_test_binary_with_args(
        &cpp_binary,
        &[&dataset_uri, &list_dataset_uri, &list_row_id],
    );
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_native_index_capabilities_consumers"]
fn test_native_index_capabilities_consumers() {
    let (lib_path, include_dir) = build_lance_c();
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let (_c_tmp, c_uri) = create_index_capability_dataset_on_disk("index_caps_c");
    let c_source = tests_dir.join("test_index_capabilities.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_index_capabilities_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "focused C index capability consumer failed to compile"
    );
    run_test_binary_with_dataset(&c_binary, &c_uri);

    let (_cpp_tmp, cpp_uri) = create_index_capability_dataset_on_disk("index_caps_cpp");
    let cpp_source = tests_dir.join("test_index_capabilities.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_index_capabilities_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "focused C++ index capability consumer failed to compile"
    );
    run_test_binary_with_dataset(&cpp_binary, &cpp_uri);
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_native_transaction_compilation_and_execution"]
fn test_native_transaction_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let (tmp, dataset_uri) = create_test_dataset_on_disk();
    let (_c_schema_tmp, c_schema_uri) = create_native_schema_fixture("c_native_schema");
    let (_cpp_schema_tmp, cpp_schema_uri) = create_native_schema_fixture("cpp_native_schema");
    let (_c_blob_publication_tmp, c_blob_publication_uri) =
        create_blob_publication_dataset_on_disk();
    let (_cpp_blob_publication_tmp, cpp_blob_publication_uri) =
        create_blob_publication_dataset_on_disk();
    let (_c_blob_append_tmp, c_blob_append_uri) = create_blob_publication_dataset_on_disk();
    let (_cpp_blob_append_tmp, cpp_blob_append_uri) = create_blob_publication_dataset_on_disk();
    let base = tmp.path().join("native_transactions");
    std::fs::create_dir_all(&base).unwrap();
    // The consumers receive file URIs: they only use these locations through
    // the dataset and file-session APIs, and a URI keeps Windows paths free of
    // backslashes that would need escaping in JSON.
    let dataset_uri = local_uri::file_uri(Path::new(&dataset_uri));
    let base = local_uri::file_uri(&base);
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let c_source = tests_dir.join("test_transaction.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_transaction_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C transaction test compilation failed"
    );
    let c_schema_uri = local_uri::file_uri(Path::new(&c_schema_uri));
    let c_blob_publication_uri = local_uri::file_uri(Path::new(&c_blob_publication_uri));
    let c_blob_append_uri = local_uri::file_uri(Path::new(&c_blob_append_uri));
    run_test_binary_with_args(
        &c_binary,
        &[
            &dataset_uri,
            &base,
            &c_schema_uri,
            &c_blob_publication_uri,
            &c_blob_append_uri,
        ],
    );

    let cpp_source = tests_dir.join("test_transaction.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_transaction_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "C++ transaction test compilation failed"
    );
    let cpp_schema_uri = local_uri::file_uri(Path::new(&cpp_schema_uri));
    let cpp_blob_publication_uri = local_uri::file_uri(Path::new(&cpp_blob_publication_uri));
    let cpp_blob_append_uri = local_uri::file_uri(Path::new(&cpp_blob_append_uri));
    run_test_binary_with_args(
        &cpp_binary,
        &[
            &dataset_uri,
            &base,
            &cpp_schema_uri,
            &cpp_blob_publication_uri,
            &cpp_blob_append_uri,
        ],
    );
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_native_fragment_mutation_consumers"]
fn test_native_fragment_mutation_consumers() {
    let (lib_path, include_dir) = build_lance_c();
    let c_add = create_fragment_mutation_dataset_on_disk("c_fragment_mutation_add");
    let c_merge = create_fragment_mutation_dataset_on_disk("c_fragment_mutation_merge");
    let c_update = create_fragment_mutation_dataset_on_disk("c_fragment_mutation_update");
    let c_write = create_fragment_mutation_dataset_on_disk("c_fragment_mutation_write");
    let c_delete = create_fragment_mutation_dataset_on_disk("c_fragment_mutation_delete");
    let cpp_add = create_fragment_mutation_dataset_on_disk("cpp_fragment_mutation_add");
    let cpp_merge = create_fragment_mutation_dataset_on_disk("cpp_fragment_mutation_merge");
    let cpp_update = create_fragment_mutation_dataset_on_disk("cpp_fragment_mutation_update");
    let cpp_write = create_fragment_mutation_dataset_on_disk("cpp_fragment_mutation_write");
    let cpp_delete = create_fragment_mutation_dataset_on_disk("cpp_fragment_mutation_delete");
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let c_source = tests_dir.join("test_fragment_mutation.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_fragment_mutation_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C fragment mutation consumer failed to compile"
    );
    run_test_binary_with_args(
        &c_binary,
        &[&c_add.1, &c_merge.1, &c_update.1, &c_write.1, &c_delete.1],
    );

    let cpp_source = tests_dir.join("test_fragment_mutation.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_fragment_mutation_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "C++ fragment mutation consumer failed to compile"
    );
    run_test_binary_with_args(
        &cpp_binary,
        &[
            &cpp_add.1,
            &cpp_merge.1,
            &cpp_update.1,
            &cpp_write.1,
            &cpp_delete.1,
        ],
    );
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_native_data_overlay_consumers"]
fn test_native_data_overlay_consumers() {
    let (lib_path, include_dir) = build_lance_c();
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let (_c_tmp, c_uri) = create_overlay_dataset_on_disk("data_overlay_c");
    let c_source = tests_dir.join("test_data_overlay.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_data_overlay_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C data overlay consumer failed to compile"
    );
    run_test_binary_with_dataset(&c_binary, &c_uri);

    let (_cpp_tmp, cpp_uri) = create_overlay_dataset_on_disk("data_overlay_cpp");
    let cpp_source = tests_dir.join("test_data_overlay.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_data_overlay_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "C++ data overlay consumer failed to compile"
    );
    run_test_binary_with_dataset(&cpp_binary, &cpp_uri);
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_raw_file_native_compilation_and_execution"]
fn test_raw_file_native_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let base = tempfile::tempdir().unwrap();
    // The raw-file consumers read the released 14.0.2 Blob v2 fixture from the
    // scratch directory they already receive as argv[1].
    let fixture_dir = base.path().join("blob_v2_raw_reader");
    std::fs::create_dir_all(&fixture_dir).unwrap();
    std::fs::write(
        fixture_dir.join("blob_v2_raw.lance"),
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/test_data/v14.0.2/blob_v2_raw_reader/blob_v2_raw.lance"
        )),
    )
    .unwrap();
    let base_path = base.path().to_str().unwrap();
    let base_uri = local_uri::file_uri(base.path());
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let c_source = tests_dir.join("test_file_api.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_file_api_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C raw-file test compilation failed"
    );
    run_test_binary_with_args(&c_binary, &[base_path, &base_uri]);

    let cpp_source = tests_dir.join("test_file_api.cpp");
    let cpp_session_source = tests_dir.join("test_file_session.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_file_api_cpp");
    assert!(
        compile_cpp_test(
            &[&cpp_source, &cpp_session_source],
            &cpp_binary,
            &include_dir,
            &lib_path,
        ),
        "C++ raw-file test compilation failed"
    );
    run_test_binary_with_args(&cpp_binary, &[base_path, &base_uri]);
    #[cfg(unix)]
    run_test_binary_with_args(&cpp_binary, &[base_path, &base_uri, "write-failure"]);
}

/// A fresh C executable must initialize OpenDAL even when archive constructors are omitted.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a C compiler, Python 3, and building the static library"]
fn test_static_oss_transport() {
    let static_library = build_lance_c_static();
    let status = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/static_oss_transport_test.py"))
        .arg(static_library)
        .status()
        .expect("failed to run the static OSS transport test");
    assert!(status.success(), "static OSS HTTP transport test failed");
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_native_namespace_compilation_and_execution"]
fn test_native_namespace_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let c_source = tests_dir.join("test_namespace.c");
    let root_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path().to_str().unwrap();
    let root_uri = local_uri::file_uri(root_dir.path());
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_namespace_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C native namespace test compilation failed"
    );
    run_test_binary_with_args(&c_binary, &[root, &root_uri]);

    let cpp_source = tests_dir.join("test_namespace.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_namespace_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "C++ native namespace test compilation failed"
    );
    run_test_binary_with_dataset(&cpp_binary, root);
}

/// Create the multi-fragment SQL dataset: three fragments of ten rows each.
///
/// Version 1 creates ids 1..=10, then two appends add 11..=20 and 21..=30, so
/// the dataset also serves as the plain (non-stable-row-id) dataset the delta
/// consumer compares between versions 1 and 2.
fn create_sql_multi_fragment_dataset() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("sql_multi_fragment")
        .to_str()
        .unwrap()
        .to_string();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("name", DataType::Utf8, true),
        Field::new("score", DataType::Int32, true),
    ]));

    let make_batch = |first_id: i32| {
        let ids: Vec<i32> = (first_id..first_id + 10).collect();
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int32Array::from(ids.clone())),
                Arc::new(StringArray::from_iter_values(
                    ids.iter().map(|id| format!("name-{id}")),
                )),
                Arc::new(Int32Array::from_iter_values(ids.iter().map(|id| id * 10))),
            ],
        )
        .unwrap()
    };

    lance_c::runtime::block_on(async {
        for (first_id, mode) in [
            (1i32, WriteMode::Create),
            (11, WriteMode::Append),
            (21, WriteMode::Append),
        ] {
            Dataset::write(
                arrow::record_batch::RecordBatchIterator::new(
                    vec![Ok(make_batch(first_id))],
                    schema.clone(),
                ),
                &uri,
                Some(WriteParams {
                    mode,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        }
    });

    (tmp, uri)
}

/// Create the history dataset the SQL and delta consumers share.
///
/// Version history, with stable row ids from the start:
///
/// - v1 creates ids 1..=4 (`a`..`d`)
/// - v2 appends ids 5 and 6 (`e`, `f`)
/// - v3 updates id 2 to `updated-2`
/// - v4 deletes id 3
/// - v5 upserts id 6 and inserts id 7
///
/// Returns the commit timestamps so the caller can turn two of them into a
/// date-mode window.
fn create_sql_delta_history_dataset() -> (tempfile::TempDir, String, Vec<(i64, u32)>) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("sql_delta_history")
        .to_str()
        .unwrap()
        .to_string();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("name", DataType::Utf8, true),
        Field::new("score", DataType::Int32, true),
    ]));

    let make_batch = |rows: &[(i32, &str)]| {
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int32Array::from_iter_values(rows.iter().map(|row| row.0))),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.1))),
                Arc::new(Int32Array::from_iter_values(
                    rows.iter().map(|row| row.0 * 10),
                )),
            ],
        )
        .unwrap()
    };

    let iterator = |batch: RecordBatch| {
        arrow::record_batch::RecordBatchIterator::new(vec![Ok(batch)], schema.clone())
    };

    let timestamps = lance_c::runtime::block_on(async {
        let mut dataset = Dataset::write(
            iterator(make_batch(&[(1, "a"), (2, "b"), (3, "c"), (4, "d")])),
            &uri,
            Some(WriteParams {
                mode: WriteMode::Create,
                enable_stable_row_ids: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        dataset
            .append(iterator(make_batch(&[(5, "e"), (6, "f")])), None)
            .await
            .unwrap();
        lance::dataset::UpdateBuilder::new(Arc::new(dataset.clone()))
            .update_where("id = 2")
            .unwrap()
            .set("name", "'updated-2'")
            .unwrap()
            .build()
            .unwrap()
            .execute()
            .await
            .unwrap();
        dataset.delete("id = 3").await.unwrap();

        let mut merge = lance::dataset::write::merge_insert::MergeInsertBuilder::try_new(
            Arc::new(dataset.clone()),
            vec!["id".to_string()],
        )
        .unwrap();
        merge
            .when_matched(lance::dataset::write::merge_insert::WhenMatched::UpdateAll)
            .when_not_matched(lance::dataset::write::merge_insert::WhenNotMatched::InsertAll);
        merge
            .try_build()
            .unwrap()
            .execute_batches(vec![make_batch(&[(6, "upserted-6"), (7, "g")])])
            .await
            .unwrap();

        let versions = Dataset::open(&uri).await.unwrap().versions().await.unwrap();
        assert_eq!(versions.len(), 5, "history records one version per commit");
        versions
            .iter()
            .map(|version| {
                (
                    version.timestamp.timestamp(),
                    version.timestamp.timestamp_subsec_nanos(),
                )
            })
            .collect::<Vec<_>>()
    });

    (tmp, uri, timestamps)
}

/// Create the blob-v2 dataset the SQL blob-handling modes read.
///
/// Three rows: an inline-sized payload, a null and a longer payload.
fn create_sql_delta_blob_dataset() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("sql_delta_blob")
        .to_str()
        .unwrap()
        .to_string();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        lance::blob_field_with_options(
            "blob",
            true,
            lance::BlobFieldOptions {
                inline_size_threshold: Some(8),
                dedicated_size_threshold: std::num::NonZeroUsize::new(64),
            },
        ),
    ]));

    let mut blobs = lance::BlobArrayBuilder::new(3);
    blobs.push_bytes(b"inline-blob").unwrap();
    blobs.push_null().unwrap();
    blobs
        .push_bytes(b"another-blob-value-longer-than-inline")
        .unwrap();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from_iter_values(1..=3)),
            blobs.finish().unwrap(),
        ],
    )
    .unwrap();

    lance_c::runtime::block_on(async {
        Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(batch)], schema.clone()),
            &uri,
            Some(WriteParams {
                mode: WriteMode::Create,
                data_storage_version: Some(LanceFileVersion::V2_2),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    });

    (tmp, uri)
}

/// Resolve a date window to the version range the native delta reader uses:
/// the begin timestamp is exclusive, the end timestamp inclusive.
fn resolve_sql_delta_window(uri: &str, begin: (i64, u32), end: (i64, u32)) -> (u64, u64) {
    let versions = lance_c::runtime::block_on(async {
        let dataset = Dataset::open(uri).await.unwrap();
        dataset.versions().await.unwrap()
    });
    let mut begin_version = 0_u64;
    let mut end_version = 0_u64;
    for version in &versions {
        let stamp = (
            version.timestamp.timestamp(),
            version.timestamp.timestamp_subsec_nanos(),
        );
        if stamp < begin && version.version > begin_version {
            begin_version = version.version;
        }
        if stamp <= end && version.version > end_version {
            end_version = version.version;
        }
    }
    (begin_version, end_version)
}

/// Real C11 and C++20 consumers of the native SQL and delta APIs.
#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_native_sql_delta_compilation_and_execution"]
fn test_native_sql_delta_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let (_sql_tmp, sql_uri) = create_sql_multi_fragment_dataset();
    let (_history_tmp, history_uri, timestamps) = create_sql_delta_history_dataset();
    let (_blob_tmp, blob_uri) = create_sql_delta_blob_dataset();
    assert_eq!(timestamps.len(), 5, "history fixture versions");

    // A window from version 2 (exclusive) to version 5 (inclusive): the
    // inserted, updated and deleted change sets are all non-empty there. The
    // begin date is exclusive, so opening the window at version 3's commit
    // timestamp resolves the begin to version 2.
    let begin = timestamps[2];
    let end = timestamps[4];
    let (resolved_begin, resolved_end) = resolve_sql_delta_window(&history_uri, begin, end);
    assert_eq!(resolved_begin, 2, "begin resolves to the exclusive version");
    assert_eq!(resolved_end, 5, "end resolves to the inclusive version");

    let begin_seconds = begin.0.to_string();
    let begin_nanos = begin.1.to_string();
    let end_seconds = end.0.to_string();
    let end_nanos = end.1.to_string();
    let resolved_begin = resolved_begin.to_string();
    let resolved_end = resolved_end.to_string();

    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let c_source = tests_dir.join("test_sql.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_sql_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C native SQL test compilation failed"
    );
    run_test_binary_with_args(
        &c_binary,
        &[sql_uri.as_str(), history_uri.as_str(), blob_uri.as_str()],
    );

    let delta_source = tests_dir.join("test_delta.c");
    let delta_binary = c_toolchain::executable_path(build_dir.path(), "test_delta_c");
    assert!(
        compile_c_test(&delta_source, &delta_binary, &include_dir, &lib_path),
        "C native delta test compilation failed"
    );
    run_test_binary_with_args(
        &delta_binary,
        &[
            sql_uri.as_str(),
            history_uri.as_str(),
            blob_uri.as_str(),
            begin_seconds.as_str(),
            begin_nanos.as_str(),
            end_seconds.as_str(),
            end_nanos.as_str(),
            resolved_begin.as_str(),
            resolved_end.as_str(),
        ],
    );

    let cpp_source = tests_dir.join("test_sql_delta.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_sql_delta_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "C++ native SQL and delta test compilation failed"
    );
    run_test_binary_with_args(
        &cpp_binary,
        &[
            sql_uri.as_str(),
            history_uri.as_str(),
            blob_uri.as_str(),
            begin_seconds.as_str(),
            begin_nanos.as_str(),
            end_seconds.as_str(),
            end_nanos.as_str(),
            resolved_begin.as_str(),
            resolved_end.as_str(),
        ],
    );
}

fn create_mem_wal_dataset_on_disk() -> (tempfile::TempDir, String) {
    use std::collections::HashMap;

    let tmp = tempfile::tempdir().unwrap();
    let uri = tmp
        .path()
        .join("mem_wal_cpp_ds")
        .to_str()
        .unwrap()
        .to_string();
    let mut pk = HashMap::new();
    pk.insert(
        "lance-schema:unenforced-primary-key".to_string(),
        "true".to_string(),
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false).with_metadata(pk),
        Field::new("name", DataType::Utf8, true),
        Field::new(
            "vector",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 4),
            true,
        ),
    ]));
    let ids = vec![1_i32, 2, 3];
    let names = vec!["a", "b", "c"];
    let flat: Vec<f32> = (0..3).flat_map(|i| vec![i as f32, 0.0, 0.0, 0.0]).collect();
    let vector = FixedSizeListArray::try_new(
        Arc::new(Field::new("item", DataType::Float32, true)),
        4,
        Arc::new(Float32Array::from(flat)),
        None,
    )
    .unwrap();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from(ids)),
            Arc::new(StringArray::from(names)),
            Arc::new(vector),
        ],
    )
    .unwrap();
    lance_c::runtime::block_on(async {
        Dataset::write(
            arrow::record_batch::RecordBatchIterator::new(vec![Ok(batch)], schema),
            &uri,
            None,
        )
        .await
        .unwrap();
    });
    (tmp, uri)
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test --test compile_and_run_test -- --ignored test_mem_wal_cpp_compilation_and_execution"]
fn test_mem_wal_cpp_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let (_tmp, uri) = create_mem_wal_dataset_on_disk();
    let build_dir = tempfile::tempdir().unwrap();
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp")
        .join("mem_wal_test.cpp");
    let binary = c_toolchain::executable_path(build_dir.path(), "mem_wal_test_cpp");
    assert!(
        compile_cpp_test(&[&source], &binary, &include_dir, &lib_path),
        "C++ MemWAL test compilation failed"
    );
    run_test_binary_with_dataset(&binary, &uri);
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test -p lance-c -- --ignored test_commit_lock_native_compilation_and_execution"]
fn test_commit_lock_native_compilation_and_execution() {
    let (lib_path, include_dir) = build_lance_c();
    let (_source, source_uri) = create_test_dataset_on_disk();
    let scratch = tempfile::tempdir().unwrap();
    let scratch_path = scratch.path().to_str().unwrap();
    let build_dir = tempfile::tempdir().unwrap();
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cpp");

    let c_source = tests_dir.join("test_commit_lock.c");
    let c_binary = c_toolchain::executable_path(build_dir.path(), "test_commit_lock_c");
    assert!(
        compile_c_test(&c_source, &c_binary, &include_dir, &lib_path),
        "C commit-lock test compilation failed"
    );
    run_test_binary_with_two_args(&c_binary, &source_uri, scratch_path);

    let cpp_source = tests_dir.join("test_commit_lock.cpp");
    let cpp_binary = c_toolchain::executable_path(build_dir.path(), "test_commit_lock_cpp");
    assert!(
        compile_cpp_test(&[&cpp_source], &cpp_binary, &include_dir, &lib_path),
        "C++ commit-lock test compilation failed"
    );
    run_test_binary_with_two_args(&cpp_binary, &source_uri, scratch_path);
}

#[test]
#[ignore = "requires a C compiler; run with: cargo test --test compile_and_run_test -- --ignored test_public_c_abi_layout_matches_rust"]
fn test_public_c_abi_layout_matches_rust() {
    abi_layout::assert_public_abi();
}

#[test]
#[ignore = "requires a C compiler; run with: cargo test --test compile_and_run_test -- --ignored test_public_header_signatures_match_rust"]
fn test_public_header_signatures_match_rust() {
    header_signatures::assert_public_header_signatures();
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test --test compile_and_run_test -- --ignored test_arrow_header_include_orders"]
fn test_arrow_header_include_orders() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    let consumer_dir = manifest_dir.join("tests").join("cpp");
    let arrow_include_dir = consumer_dir.join("arrow_abi");
    let include_dirs = [include_dir.as_path(), arrow_include_dir.as_path()];

    for source_name in ["header_lance_before_arrow.c", "header_arrow_before_lance.c"] {
        let source = consumer_dir.join(source_name);
        assert!(
            compile_c_header_test(&source, &include_dirs),
            "C11 consumer with {source_name} failed to compile"
        );
    }

    for source_name in [
        "header_lance_before_arrow.cpp",
        "header_arrow_before_lance.cpp",
    ] {
        let source = consumer_dir.join(source_name);
        assert!(
            compile_cpp_header_test(&source, &include_dirs),
            "C++20 consumer with {source_name} failed to compile"
        );
    }

    let data_only_include_dir = consumer_dir.join("arrow_abi_data");
    let data_only_include_dirs = [include_dir.as_path(), data_only_include_dir.as_path()];
    let source_name = "header_data_only_before_lance.c";
    let source = consumer_dir.join(source_name);
    assert!(
        compile_c_header_test(&source, &data_only_include_dirs),
        "C11 consumer with {source_name} failed to compile"
    );

    let source_name = "header_data_only_before_lance.cpp";
    let source = consumer_dir.join(source_name);
    assert!(
        compile_cpp_header_test(&source, &data_only_include_dirs),
        "C++20 consumer with {source_name} failed to compile"
    );
}

/// Public headers callers may include directly, including the umbrella header.
const PUBLIC_HEADERS: &[&str] = &[
    "arrow_abi.h",
    "attributes.h",
    "batch.h",
    "dataset.h",
    "error.h",
    "fwd.h",
    "lance.h",
    "scanner.h",
    "version.h",
];

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test --test compile_and_run_test -- --ignored test_public_headers_are_self_contained"]
fn test_public_headers_are_self_contained() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    let build_dir = tempfile::tempdir().expect("failed to create header test directory");

    for header in PUBLIC_HEADERS {
        let c_source = build_dir.path().join(format!("self_contained_{header}.c"));
        std::fs::write(
            &c_source,
            format!("#include <lance/{header}>\nint main(void) {{ return 0; }}\n"),
        )
        .expect("failed to write C header test");
        assert!(
            compile_c_header_test(&c_source, &[include_dir.as_path()]),
            "C11 consumer including <lance/{header}> first failed to compile"
        );

        let cpp_source = build_dir
            .path()
            .join(format!("self_contained_{header}.cpp"));
        std::fs::write(
            &cpp_source,
            format!("#include <lance/{header}>\nint main() {{ return 0; }}\n"),
        )
        .expect("failed to write C++ header test");
        assert!(
            compile_cpp_header_test(&cpp_source, &[include_dir.as_path()]),
            "C++20 consumer including <lance/{header}> first failed to compile"
        );
    }
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test --test compile_and_run_test -- --ignored test_domain_header_arrow_include_orders"]
fn test_domain_header_arrow_include_orders() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    let consumer_dir = manifest_dir.join("tests").join("cpp");
    let arrow_include_dir = consumer_dir.join("arrow_abi");
    let data_only_include_dir = consumer_dir.join("arrow_abi_data");
    let build_dir = tempfile::tempdir().expect("failed to create header test directory");

    for header in ["dataset.h", "scanner.h", "batch.h"] {
        let cases = [
            (
                "lance_before_arrow",
                format!("#include <lance/{header}>\n#include <arrow/c/abi.h>\n"),
                [include_dir.as_path(), arrow_include_dir.as_path()],
            ),
            (
                "arrow_before_lance",
                format!("#include <arrow/c/abi.h>\n#include <lance/{header}>\n"),
                [include_dir.as_path(), arrow_include_dir.as_path()],
            ),
            (
                "data_only_arrow_before_lance",
                format!(
                    "#include <arrow/c/abi.h>\n#include <lance/{header}>\n\
                     #ifndef ARROW_C_STREAM_INTERFACE\n\
                     #error \"<lance/{header}> must define the Arrow stream interface\"\n\
                     #endif\n"
                ),
                [include_dir.as_path(), data_only_include_dir.as_path()],
            ),
        ];

        for (case, prefix, include_dirs) in cases {
            let c_source = build_dir.path().join(format!("{case}_{header}.c"));
            std::fs::write(
                &c_source,
                format!("{prefix}int main(void) {{ return 0; }}\n"),
            )
            .expect("failed to write C header test");
            assert!(
                compile_c_header_test(&c_source, &include_dirs),
                "C11 {case} consumer for <lance/{header}> failed to compile"
            );

            let cpp_source = build_dir.path().join(format!("{case}_{header}.cpp"));
            std::fs::write(&cpp_source, format!("{prefix}int main() {{ return 0; }}\n"))
                .expect("failed to write C++ header test");
            assert!(
                compile_cpp_header_test(&cpp_source, &include_dirs),
                "C++20 {case} consumer for <lance/{header}> failed to compile"
            );
        }
    }
}

#[test]
#[ignore = "requires C and C++ compilers; run with: cargo test --test compile_and_run_test -- --ignored test_api_attribute_contract"]
fn test_api_attribute_contract() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    let consumer_dir = manifest_dir.join("tests").join("cpp");
    let arrow_include_dir = consumer_dir.join("arrow_abi");
    let include_dirs = [include_dir.as_path(), arrow_include_dir.as_path()];

    // Warning-as-error consumers accept the annotated header.
    for (compiler, std_flag, source_name) in [
        ("clang", "-std=c11", "header_attributes.c"),
        ("clang++", "-std=c++20", "header_attributes.cpp"),
    ] {
        let source = consumer_dir.join(source_name);
        let (success, stderr) =
            compile_header_with_args(compiler, std_flag, &["-Werror"], &source, &include_dirs);
        assert!(
            success,
            "warning-as-error consumer {source_name} failed to compile:\n{stderr}"
        );
    }

    // Ignoring a LANCE_NODISCARD result is rejected under -Werror.
    for (compiler, std_flag, source_name) in [
        ("clang", "-std=c11", "header_nodiscard.c"),
        ("clang++", "-std=c++20", "header_nodiscard.cpp"),
    ] {
        let source = consumer_dir.join(source_name);
        let (success, stderr) = compile_header_with_args(
            compiler,
            std_flag,
            &["-Werror=unused-result"],
            &source,
            &include_dirs,
        );
        assert!(
            !success,
            "ignored LANCE_NODISCARD result compiled in {source_name}"
        );
        assert!(
            stderr.contains("unused-result") || stderr.contains("nodiscard"),
            "{source_name} failed without the unused-result diagnostic:\n{stderr}"
        );
    }

    // Calling the deprecated API is rejected under
    // -Werror=deprecated-declarations.
    for (compiler, std_flag, source_name) in [
        ("clang", "-std=c11", "header_deprecated_api.c"),
        ("clang++", "-std=c++20", "header_deprecated_api.cpp"),
    ] {
        let source = consumer_dir.join(source_name);
        let (success, stderr) = compile_header_with_args(
            compiler,
            std_flag,
            &["-Werror=deprecated-declarations"],
            &source,
            &include_dirs,
        );
        assert!(!success, "deprecated API call compiled in {source_name}");
        assert!(
            stderr.contains("deprecated"),
            "{source_name} failed without the deprecation diagnostic:\n{stderr}"
        );
    }
}

#[test]
#[ignore = "requires C++ compiler (c++); run with: cargo test -p lance-c -- --ignored test_cpp_narrow_read_header_link"]
fn test_cpp_narrow_read_header_link() {
    let (lib_path, include_dir) = build_lance_c();
    let (_dataset_tmp, dataset_uri) = create_test_dataset_on_disk();
    let build_dir = tempfile::tempdir().expect("failed to create mixed consumer directory");

    let helper = build_dir.path().join("narrow_helper.cpp");
    std::fs::write(
        &helper,
        r#"#include <lance/detail/declarations.hpp>
#include <lance/detail/inline/read.hpp>

uint64_t narrow_count_rows(const lance::Dataset& dataset) {
    return dataset.count_rows();
}
"#,
    )
    .expect("failed to write narrow helper");

    let main = build_dir.path().join("mixed_main.cpp");
    std::fs::write(
        &main,
        r#"#include <lance/lance.hpp>

#include <cstdint>

uint64_t narrow_count_rows(const lance::Dataset& dataset);

int main(int argc, char** argv) {
    if (argc != 2) return 2;
    auto dataset = lance::Dataset::open(argv[1]);
    auto scanner = dataset.scan();
    scanner.limit(1);
    ArrowArrayStream stream{};
    scanner.to_arrow_stream(&stream);
    if (stream.release) stream.release(&stream);
    return narrow_count_rows(dataset) == dataset.count_rows() ? 0 : 1;
}
"#,
    )
    .expect("failed to write umbrella consumer");

    let binary = c_toolchain::executable_path(build_dir.path(), "mixed_read");
    assert!(
        compile_cpp_test(
            &[helper.as_path(), main.as_path()],
            &binary,
            &include_dir,
            &lib_path
        ),
        "mixed umbrella/narrow C++ consumer failed to compile or link"
    );

    let output = Command::new(&binary)
        .arg(&dataset_uri)
        .output()
        .unwrap_or_else(|error| panic!("failed to run mixed consumer: {error}"));
    assert!(
        output.status.success(),
        "mixed umbrella/narrow consumer failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires C++ compiler (c++); run with: cargo test -p lance-c -- --ignored test_cpp_narrow_open_paths"]
fn test_cpp_narrow_open_paths() {
    let (lib_path, include_dir) = build_lance_c();
    let (_dataset_tmp, dataset_uri) = create_test_dataset_on_disk();
    let build_dir = tempfile::tempdir().expect("failed to create narrow open consumer directory");

    let source = build_dir.path().join("narrow_open.cpp");
    std::fs::write(
        &source,
        r#"#include <lance/detail/declarations.hpp>
#include <lance/detail/inline/read.hpp>

int main(int argc, char** argv) {
    if (argc != 2) return 2;

    auto base = lance::Dataset::open(argv[1]);
    auto rows = base.count_rows();

    lance::DatasetOpenOptions options{};
    auto with_options = lance::Dataset::open_with_options(argv[1], options);

    lance::Session session(std::uint64_t{1} << 20, std::uint64_t{1} << 20);
    auto with_session = lance::Dataset::open_with_session(session, argv[1]);

    auto with_commit_lock =
        lance::Dataset::open_with_commit_lock(argv[1], nullptr, 0, nullptr, nullptr);

    auto scanner = with_options.scan();
    scanner.limit(1);
    ArrowArrayStream stream{};
    scanner.to_arrow_stream(&stream);
    if (stream.release) stream.release(&stream);

    return rows == with_session.count_rows() &&
                   with_commit_lock.version() == with_options.version()
               ? 0
               : 1;
}
"#,
    )
    .expect("failed to write narrow open consumer");

    let binary = c_toolchain::executable_path(build_dir.path(), "narrow_open");
    assert!(
        compile_cpp_test(&[source.as_path()], &binary, &include_dir, &lib_path),
        "narrow-only C++ open consumer failed to compile or link"
    );

    let output = Command::new(&binary)
        .arg(&dataset_uri)
        .output()
        .unwrap_or_else(|error| panic!("failed to run narrow open consumer: {error}"));
    assert!(
        output.status.success(),
        "narrow-only open consumer failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires C++ compiler (c++); run with: cargo test -p lance-c -- --ignored test_cpp_narrow_owning_streams"]
fn test_cpp_narrow_owning_streams() {
    let (lib_path, include_dir) = build_lance_c();
    let (_dataset_tmp, dataset_uri) = create_test_dataset_on_disk();
    let build_dir = tempfile::tempdir().expect("failed to create narrow owning-stream directory");

    let source = build_dir.path().join("narrow_owning_streams.cpp");
    std::fs::write(
        &source,
        r#"#include <lance/detail/declarations.hpp>
#include <lance/detail/inline/read.hpp>

#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <type_traits>
#include <utility>

static void counting_release(ArrowArrayStream* stream) {
    auto* releases = static_cast<int*>(stream->private_data);
    ++*releases;
    stream->release = nullptr;
}

static uint64_t drain(ArrowArrayStream& stream) {
    uint64_t rows = 0;
    for (;;) {
        ArrowArray batch{};
        const int status = stream.get_next(&stream, &batch);
        if (status != 0) {
            const char* message =
                stream.get_last_error ? stream.get_last_error(&stream) : nullptr;
            std::fprintf(stderr, "get_next failed: %s\n",
                         message ? message : "(no message)");
            std::abort();
        }
        if (batch.release == nullptr) break;
        rows += static_cast<uint64_t>(batch.length);
        batch.release(&batch);
    }
    return rows;
}

int main(int argc, char** argv) {
    assert(argc == 2);

    auto dataset = lance::Dataset::open(argv[1]);
    ArrowArrayStream raw_stream{};
    ArrowArrayStream* raw_out = &raw_stream;

    // Braced/null resolution stays on the caller-owned raw-out overload.
    static_assert(
        std::is_same_v<decltype(dataset.take_rows({}, {})), lance::ArrowStream>);
    static_assert(
        std::is_same_v<decltype(dataset.take_rows({}, {}, raw_out)), void>);
    static_assert(
        std::is_same_v<decltype(dataset.take(nullptr, 0, raw_out)), void>);
    static_assert(std::is_same_v<decltype(std::declval<lance::Scanner&>().to_arrow_stream()),
                                 lance::ArrowStream>);
    static_assert(std::is_same_v<decltype(std::declval<lance::Scanner&>().to_arrow_stream(raw_out)),
                                 void>);

    int releases = 0;
    {
        ArrowArrayStream raw{};
        raw.private_data = &releases;
        raw.release = counting_release;
        lance::ArrowStream source(raw);
        auto moved = std::move(source);
        assert(!source);
        assert(moved);
        moved.reset();
        assert(releases == 1);
    }
    assert(releases == 1);

    const uint64_t expected_rows = dataset.count_rows();
    assert(expected_rows > 0);

    auto scanner = dataset.scan();
    ArrowArrayStream caller_stream{};
    scanner.to_arrow_stream(&caller_stream);
    const uint64_t raw_rows = drain(caller_stream);
    if (caller_stream.release) caller_stream.release(&caller_stream);
    assert(raw_rows == expected_rows);

    auto owning_scanner = dataset.scan();
    auto owning_stream = owning_scanner.to_arrow_stream();
    assert(drain(*owning_stream.get()) == expected_rows);

    auto empty_owned = dataset.take_rows(nullptr, 0);
    assert(drain(*empty_owned.get()) == 0);

    ArrowArrayStream empty_raw{};
    dataset.take_rows(nullptr, 0, &empty_raw);
    assert(drain(empty_raw) == 0);
    if (empty_raw.release) empty_raw.release(&empty_raw);

    return 0;
}
"#,
    )
    .expect("failed to write narrow owning-stream consumer");

    let binary = c_toolchain::executable_path(build_dir.path(), "narrow_owning_streams");
    assert!(
        compile_cpp_test(&[source.as_path()], &binary, &include_dir, &lib_path),
        "narrow-only owning-stream consumer failed to compile or link"
    );

    let output = Command::new(&binary)
        .arg(&dataset_uri)
        .output()
        .unwrap_or_else(|error| panic!("failed to run narrow owning-stream consumer: {error}"));
    assert!(
        output.status.success(),
        "narrow-only owning-stream consumer failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
