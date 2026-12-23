use std::fs;

use serde_json::json;

use super::Client;
use super::Workspace;
use super::file_uri;

fn rules(client: &mut Client, ws: &Workspace, source: &str) -> Vec<(String, u64)> {
    let response = client.request(
        10,
        "workspace/executeCommand",
        json!({"command":"pesto.gotoBazelRules", "arguments":[file_uri(ws, source)]}),
    );
    let mut locations: Vec<_> = response
        .as_array()
        .unwrap()
        .iter()
        .map(|loc| {
            assert_eq!(loc["range"]["start"]["character"], 0, "{loc}");
            (
                loc["uri"].as_str().unwrap().to_owned(),
                loc["range"]["start"]["line"].as_u64().unwrap(),
            )
        })
        .collect();
    locations.sort();
    locations
}

#[test]
fn match_complete_package_relative_paths_and_skip_unrelated_strings() {
    let ws = Workspace::new("source_paths");
    fs::create_dir(ws.0.join("src")).unwrap();
    fs::write(ws.0.join("main.cc"), "").unwrap();
    fs::write(ws.0.join("src/main.cc"), "").unwrap();
    fs::write(
        ws.0.join("BUILD.bazel"),
        "cc_library(name='root', srcs=['main.cc'])\n\
         cc_library(name='relative', srcs=['src/main.cc'], data=[':src/main.cc'])\n\
         cc_library(name='colon', srcs=[':src/main.cc'])\n\
         filegroup(name='tag', tags=['src/main.cc'])\n\
         genrule(name='text', cmd='//:src/main.cc', outs=['out'])\n\
         cc_library(name='flag', copts=['src/main.cc'])\n\
         cc_library(name='joined', srcs=['src/main.cc' + '.other'])\n",
    )
    .unwrap();
    fs::create_dir(ws.0.join("app")).unwrap();
    fs::write(
        ws.0.join("app/BUILD"),
        "genrule(name='global', tools=['//:src/main.cc'])\n\
         filegroup(name='unrelated', srcs=['src/main.cc'])\n",
    )
    .unwrap();
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let build = file_uri(&ws, "BUILD.bazel");
    assert_eq!(rules(&mut client, &ws, "main.cc"), [(build.clone(), 0)]);
    assert_eq!(
        rules(&mut client, &ws, "src/main.cc"),
        [
            (build.clone(), 1),
            (build, 2),
            (file_uri(&ws, "app/BUILD"), 0)
        ]
    );
    client.shutdown();
}

#[test]
fn do_not_cross_package_or_repository_boundaries() {
    let ws = Workspace::new("source_repos");
    fs::create_dir_all(ws.0.join("sub/lib")).unwrap();
    fs::write(ws.0.join("sub/MODULE.bazel"), "module(name='other')").unwrap();
    fs::create_dir(ws.0.join("lib")).unwrap();
    for prefix in ["", "sub/"] {
        fs::write(ws.0.join(format!("{prefix}lib/api.h")), "").unwrap();
        fs::write(
            ws.0.join(format!("{prefix}lib/BUILD")),
            "cc_library(name='library', hdrs=['api.h'])\n",
        )
        .unwrap();
        fs::write(
            ws.0.join(format!("{prefix}BUILD.bazel")),
            "filegroup(name='absolute', srcs=['//lib:api.h'])\n\
             filegroup(name='wrong_package', srcs=['lib/api.h'])\n",
        )
        .unwrap();
    }
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    for prefix in ["", "sub/"] {
        assert_eq!(
            rules(&mut client, &ws, &format!("{prefix}lib/api.h")),
            [
                (file_uri(&ws, &format!("{prefix}BUILD.bazel")), 0),
                (file_uri(&ws, &format!("{prefix}lib/BUILD")), 0)
            ]
        );
    }
    client.shutdown();
}

#[test]
fn custom_rule_schema_distinguishes_labels_from_strings_and_destination_paths() {
    let ws = Workspace::new("source_schema");
    fs::write(ws.0.join("boot.bin"), "").unwrap();
    fs::write(
        ws.0.join("defs.bzl"),
        "def _impl(ctx):\n    pass\n\
         image = rule(implementation = _impl, attrs = {\n\
             'boot': attr.label(), 'inputs': attr.label_list(), 'data': attr.string(),\n\
             'files': attr.label_keyed_string_dict(),\n\
         })\n",
    )
    .unwrap();
    fs::write(
        ws.0.join("BUILD.bazel"),
        "load(':defs.bzl', 'image')\n\
         image(name='boot', boot='boot.bin')\n\
         image(name='inputs', inputs=[':boot.bin'])\n\
         image(name='mapped', files={'//:boot.bin': '/boot'})\n\
         image(name='description', data='boot.bin')\n\
         image(name='destination', files={'other.bin': 'boot.bin'})\n",
    )
    .unwrap();
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let build = file_uri(&ws, "BUILD.bazel");
    assert_eq!(
        rules(&mut client, &ws, "boot.bin"),
        [(build.clone(), 1), (build.clone(), 2), (build, 3)]
    );
    client.shutdown();
}

#[test]
fn match_literal_inputs_in_wrappers_lists_and_select_values() {
    let ws = Workspace::new("source_wrappers");
    fs::write(ws.0.join("lib.rs"), "").unwrap();
    fs::write(
        ws.0.join("defs.bzl"),
        "def wrapper(name, srcs, **kwargs):\n    native.filegroup(name=name, srcs=srcs)\n",
    )
    .unwrap();
    fs::write(
        ws.0.join("BUILD.bazel"),
        "load(':defs.bzl', 'wrapper')\n\
         wrapper(name='wrapped', srcs=['lib.rs'])\n\
         rust_test(name='tests', srcs=['lib.rs'] + glob(['tests/*.rs']))\n\
         rust_library(name='choose', srcs=select({'//conditions:default': [':lib.rs']}))\n\
         rust_library(name='embedded', compile_data=['lib.rs'])\n\
         rust_library(name='condition', srcs=select({'//:lib.rs': ['other.rs']}))\n\
         wrapper(name='text', srcs=[], description='lib.rs')\n\
         rust_library(name='computed', srcs=['lib.rs' + '.other'])\n",
    )
    .unwrap();
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let build = file_uri(&ws, "BUILD.bazel");
    assert_eq!(
        rules(&mut client, &ws, "lib.rs"),
        [
            (build.clone(), 1),
            (build.clone(), 2),
            (build.clone(), 3),
            (build, 4)
        ]
    );
    client.shutdown();
}

#[test]
fn check_the_owning_build_without_workspace_indexing() {
    let ws = Workspace::new("source_unindexed");
    fs::create_dir(ws.0.join("src")).unwrap();
    fs::write(ws.0.join("src/lib.rs"), "").unwrap();
    fs::write(
        ws.0.join("BUILD.bazel"),
        "rust_library(name='lib', srcs=['src/lib.rs'], crate_root=':src/lib.rs')\n\
         filegroup(name='text', tags=['src/lib.rs'])\n\
         rust_test(name='other', srcs=['lib.rs'])\n",
    )
    .unwrap();
    let mut client = Client::indexed(&ws, &["--local_only", "--disable_workspace_indexing"]);
    assert_eq!(
        rules(&mut client, &ws, "src/lib.rs"),
        [(file_uri(&ws, "BUILD.bazel"), 0)]
    );
    client.shutdown();
}

#[test]
fn prefer_open_build_uri_and_contents_then_restore_disk_on_close() {
    let ws = Workspace::new("source_overlay");
    fs::write(ws.0.join("lib.rs"), "").unwrap();
    fs::write(
        ws.0.join("BUILD.bazel"),
        "rust_library(name='lib', srcs=['lib.rs'])\n",
    )
    .unwrap();
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let disk = file_uri(&ws, "BUILD.bazel");
    let editor = disk.replace("BUILD.bazel", "%42UILD.bazel");
    client.open(
        &editor,
        "rust_library(name='text', tags=['lib.rs'])\n\
         rust_library(name='lib', crate_root='lib.rs')\n",
    );
    assert_eq!(rules(&mut client, &ws, "lib.rs"), [(editor.clone(), 1)]);
    client.notify(
        "textDocument/didClose",
        json!({"textDocument":{"uri":editor}}),
    );
    assert_eq!(rules(&mut client, &ws, "lib.rs"), [(disk, 0)]);
    client.shutdown();
}
