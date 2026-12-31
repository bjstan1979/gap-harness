use super::*;

fn fixture() -> (tempfile::TempDir, Registry) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugins/agent-speech-bridge");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.json"),
        include_str!("../../../plugins/agent-speech-bridge/plugin.json"),
    )
    .unwrap();
    assert!(Registry::from_root(tmp.path()).unwrap().0.is_empty());
    fs::write(
        tmp.path().join("plugins.json"),
        r#"["agent-speech-bridge"]"#,
    )
    .unwrap();
    let registry = Registry::from_root(tmp.path()).unwrap();
    (tmp, registry)
}

#[test]
fn management_persists_and_rejects_invalid_changes() {
    let (tmp, _) = fixture();
    let root = tmp.path();
    let id = "agent-speech-bridge";
    fs::remove_file(root.join("plugins.json")).unwrap();
    assert!(!installed(root).unwrap()[id]);
    set_enabled(root, id, true).unwrap();
    assert!(installed(root).unwrap()[id]);
    assert!(set_enabled(root, "missing", true).is_err());
    assert_eq!(Registry::from_root(root).unwrap().0.len(), 1);
    set_enabled(root, id, false).unwrap();
    assert!(!installed(root).unwrap()[id]);
    assert!(Registry::from_root(root).unwrap().0.is_empty());
}

#[test]
fn explicit_enablement_and_validation() {
    let (tmp, registry) = fixture();
    let mut s = String::new();
    Registry::default().append_prompt(&mut s);
    assert!(s.is_empty());
    registry.append_prompt(&mut s);
    assert!(s.contains("<gap-speech>"));
    for bad in [
        r#"["../outside"]"#,
        r#"["agent-speech-bridge","agent-speech-bridge"]"#,
    ] {
        fs::write(tmp.path().join("plugins.json"), bad).unwrap();
        assert!(Registry::from_root(tmp.path()).is_err());
    }
    let dir = &registry.0[0].dir;
    fs::write(
        tmp.path().join("plugins.json"),
        r#"["agent-speech-bridge"]"#,
    )
    .unwrap();
    let path = dir.join("plugin.json");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        manifest.replace("\"api_version\": 1", "\"api_version\": 99"),
    )
    .unwrap();
    assert!(Registry::from_root(tmp.path()).is_err());
}

#[test]
fn live_and_saved_match_across_every_split() {
    let (_tmp, mut r) = fixture();
    let mut other = r.0[0].clone();
    other.output.as_mut().unwrap().name = "title".into();
    r.0.push(other);
    for (input, body, count) in [
        (
            "好。\n<gap-speech>完成。</gap-speech>\n<gap-title>标题</gap-title>\n",
            "好。",
            2,
        ),
        ("a\n<gap-s", "a\n<gap-s", 0),
        (
            "a\n<gap-other>x</gap-other>",
            "a\n<gap-other>x</gap-other>",
            0,
        ),
        (
            "a\n<gap-speech>x</gap-speech>\nb",
            "a\n<gap-speech>x</gap-speech>\nb",
            0,
        ),
        ("a\n<gap-speech></gap-speech>", "a", 0),
    ] {
        let mut saved = input.to_owned();
        assert_eq!(r.extract(&mut saved).len(), count);
        assert_eq!(saved, body);
        for (i, _) in input.char_indices() {
            let mut f = r.filter();
            let live = f.push(input[..i].into()) + &f.push(input[i..].into()) + &f.finish(&r);
            assert_eq!(live, body);
        }
    }
}

#[tokio::test]
#[ignore = "requires Python from the sample manifest; mocks playback"]
async fn plugin_process_round_trip() {
    let (_tmp, r) = fixture();
    let dir = r.0[0].dir.clone();
    fs::write(
        dir.join("adapter.py"),
        include_str!("../../../plugins/agent-speech-bridge/plugin.py"),
    )
    .unwrap();
    fs::write(
        dir.join("plugin.py"),
        r#"import subprocess, runpy, json, sys, io
from pathlib import Path
payload = json.load(sys.stdin)
assert payload['output'] == {'speech':'完成。'}
sys.stdin = io.StringIO(json.dumps(payload))
def fake(args, **kwargs):
    assert args[-6:] == ['speak','--stdin','--title','gap-harness','--client','gap-harness']
    Path('received').write_bytes(kwargs['input'])
    return subprocess.CompletedProcess(args,0,b'{"ok":true}')
subprocess.run = fake
runpy.run_path('adapter.py',run_name='__main__')
"#,
    )
    .unwrap();
    let turn = uuid::Uuid::new_v4();
    r.clone()
        .dispatch(turn, Outputs::new(), |msg| panic!("{msg}"))
        .await;
    assert!(!dir.join("received").exists());
    let outputs = Outputs::from([
        ("speech".into(), "完成。".into()),
        ("other".into(), "private".into()),
    ]);
    r.dispatch(turn, outputs, |msg| panic!("{msg}")).await;
    assert_eq!(fs::read_to_string(dir.join("received")).unwrap(), "完成。");
}
