//! Checkpoint resolution through the standard Hugging Face cache.

use std::path::{Path, PathBuf};

use hf_hub::{Cache, Repo, RepoType, api::sync::ApiBuilder};
use voice_core::ports::PortError;

const CHECKPOINT_FILES: [&str; 7] = [
    "config.json",
    "generation_config.json",
    "vocab.json",
    "merges.txt",
    "model.safetensors",
    "speech_tokenizer/config.json",
    "speech_tokenizer/model.safetensors",
];

fn checkpoint_error(model: &str, detail: impl std::fmt::Display) -> PortError {
    PortError::Failed(format!("Qwen3 TTS checkpoint {model:?}: {detail}"))
}

pub(super) fn resolve(model: &str) -> Result<PathBuf, PortError> {
    resolve_with_cache(model, &Cache::from_env(), ApiBuilder::from_env)
}

fn resolve_with_cache(
    model: &str,
    cache: &Cache,
    api: impl FnOnce() -> ApiBuilder,
) -> Result<PathBuf, PortError> {
    let path = Path::new(model);
    let repo_component = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    };
    let is_repo = model
        .split_once('/')
        .is_some_and(|(owner, name)| repo_component(owner) && repo_component(name));
    if !is_repo
        || !matches!(path.symlink_metadata(), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
    {
        for file in CHECKPOINT_FILES {
            let file = path.join(file);
            std::fs::File::open(&file)
                .and_then(|handle| {
                    if handle.metadata()?.is_file() {
                        Ok(())
                    } else {
                        Err(std::io::Error::other("expected a regular file"))
                    }
                })
                .map_err(|err| {
                    checkpoint_error(model, format_args!("{}: {err}", file.display()))
                })?;
        }
        return Ok(path.to_owned());
    }

    let main = Repo::new(model.to_owned(), RepoType::Model);
    let cached = cache.repo(main.clone());
    let config = cached.get("config.json");
    if let Some(root) = config.as_deref().and_then(Path::parent)
        && CHECKPOINT_FILES
            .iter()
            .all(|file| root.join(file).is_file())
    {
        return Ok(root.to_owned());
    }

    let api = api()
        .with_cache_dir(cache.path().clone())
        .with_progress(false)
        .build()
        .map_err(|err| checkpoint_error(model, err))?;
    let config = match config {
        Some(config_path) => config_path,
        None => api
            .repo(main)
            .get("config.json")
            .map_err(|err| checkpoint_error(model, format_args!("config.json: {err}")))?,
    };
    let root = config
        .parent()
        .ok_or_else(|| checkpoint_error(model, "missing snapshot directory"))?;
    let revision = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| checkpoint_error(model, "missing snapshot revision"))?;
    let snapshot = api.repo(Repo::with_revision(
        model.to_owned(),
        RepoType::Model,
        revision.to_owned(),
    ));
    for file in CHECKPOINT_FILES {
        if !root.join(file).is_file() {
            let downloaded = snapshot
                .get(file)
                .map_err(|err| checkpoint_error(model, format_args!("{file}: {err}")))?;
            if downloaded != root.join(file) {
                return Err(checkpoint_error(
                    model,
                    format_args!("{file}: unexpected snapshot"),
                ));
            }
        }
    }
    Ok(root.to_owned())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use super::*;

    const REVISION: &str = "1234567890123456789012345678901234567890";

    fn seed(cache: &Cache, repo: &str, files: &[&str]) -> PathBuf {
        let root = cache
            .path()
            .join(format!("models--{}", repo.replace('/', "--")));
        let snapshot = root.join("snapshots").join(REVISION);
        std::fs::create_dir_all(root.join("refs")).expect("refs");
        std::fs::write(root.join("refs/main"), REVISION).expect("main ref");
        for file in files {
            let path = snapshot.join(file);
            std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("directory");
            std::fs::write(path, b"cached").expect("seed file");
        }
        snapshot
    }

    #[test]
    fn explicit_paths_never_open_a_hub_client() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let cache = Cache::new(dir.path().join("hub"));
        let checkpoint = dir.path().join("local");
        std::fs::create_dir(&checkpoint).expect("checkpoint directory");
        for path in [checkpoint, dir.path().join("missing")] {
            let model = path.to_str().expect("UTF-8 path");
            assert!(resolve_with_cache(model, &cache, || panic!("unexpected Hub access")).is_err());
        }
        let obstructed = dir.path().join("obstructed");
        std::fs::write(&obstructed, b"not a directory").expect("fixture file");
        let model = obstructed.join("checkpoint");
        assert!(
            resolve_with_cache(model.to_str().expect("UTF-8 path"), &cache, || panic!(
                "unexpected Hub access"
            ))
            .is_err()
        );
    }

    #[test]
    fn complete_snapshot_is_reused_offline() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let cache = Cache::new(dir.path().join("hub"));
        let repo = "example/custom";
        let expected = seed(&cache, repo, &CHECKPOINT_FILES);
        assert_eq!(
            resolve_with_cache(repo, &cache, || panic!("unexpected Hub access")).expect("offline"),
            expected
        );
    }

    #[test]
    fn empty_preset_and_partial_custom_cache_fetch_one_snapshot() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let cache = Cache::new(dir.path().join("hub"));
        let preset = crate::tts::DEFAULT_QWEN3_1_7B_MODEL;
        let custom = "example/custom";
        let partial = seed(&cache, custom, &CHECKPOINT_FILES[..2]);
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("mock Hub");
        let endpoint = format!("http://{}", listener.local_addr().expect("mock address"));
        let server = thread::spawn(move || {
            for (model, files) in [
                (preset, CHECKPOINT_FILES.as_slice()),
                (custom, &CHECKPOINT_FILES[2..]),
            ] {
                for &file in files {
                    let revision = if model == preset && file == "config.json" {
                        "main"
                    } else {
                        REVISION
                    };
                    for range in ["bytes=0-0", "bytes=0-"] {
                        let (mut stream, _) = listener.accept().expect("mock request");
                        stream
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .expect("timeout");
                        let mut lines = BufReader::new(&stream).lines();
                        let request = lines.next().expect("request line").expect("read line");
                        assert_eq!(
                            request,
                            format!("GET /{model}/resolve/{revision}/{file} HTTP/1.1")
                        );
                        let headers: Vec<_> = lines
                            .map(|line| line.expect("header"))
                            .take_while(|line| !line.is_empty())
                            .collect();
                        assert!(
                            headers
                                .iter()
                                .any(|header| header
                                    .eq_ignore_ascii_case(&format!("Range: {range}")))
                        );
                        write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/1\r\nETag: fixture\r\nX-Repo-Commit: {REVISION}\r\nConnection: close\r\n\r\nx")
                            .expect("mock response");
                    }
                }
            }
        });
        let api = || {
            ApiBuilder::new()
                .with_endpoint(endpoint.clone())
                .with_token(None)
        };
        let fetched = resolve_with_cache(preset, &cache, api).expect("fetch preset");
        assert_eq!(fetched.file_name().expect("revision"), REVISION);
        assert!(
            CHECKPOINT_FILES
                .iter()
                .all(|file| fetched.join(file).is_file())
        );
        assert_eq!(
            resolve_with_cache(custom, &cache, api).expect("complete partial"),
            partial
        );
        assert_eq!(
            std::fs::read(partial.join("config.json")).expect("preserved cached config"),
            b"cached"
        );
        assert!(
            CHECKPOINT_FILES
                .iter()
                .all(|file| partial.join(file).is_file())
        );
        server.join().expect("mock Hub finished");
    }
}
