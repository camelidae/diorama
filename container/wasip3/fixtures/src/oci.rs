use anyhow::{Context, Result, ensure};
use reqwest::{
    Url,
    blocking::Client,
    header::{CONTENT_TYPE, LOCATION},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tar::{Archive, Builder, Header};

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const INDEX: &str = "application/vnd.oci.image.index.v1+json";

fn append<W: Write>(tar: &mut Builder<W>, path: &str, mode: u32, data: &[u8]) -> Result<()> {
    let mut header = Header::new_ustar();
    header.set_mode(mode);
    header.set_size(data.len() as u64);
    tar.append_data(&mut header, path, data)?;
    Ok(())
}

fn blob<W: Write>(tar: &mut Builder<W>, media: &str, bytes: &[u8]) -> Result<Value> {
    let hash = hex::encode(Sha256::digest(bytes));
    append(tar, &format!("blobs/sha256/{hash}"), 0o644, bytes)?;
    Ok(json!({"mediaType":media,"digest":format!("sha256:{hash}"),"size":bytes.len()}))
}

pub fn image(wasm: &Path, output: &Path, name: &str) -> Result<()> {
    let mut layer = Builder::new(Vec::new());
    append(&mut layer, "probe.wasm", 0o444, &fs::read(wasm)?)?;
    let mut archive = Builder::new(File::create(output)?);
    let layer = blob(
        &mut archive,
        "application/vnd.oci.image.layer.v1.tar",
        &layer.into_inner()?,
    )?;
    let config = json!({
        "architecture": "wasm32",
        "os": "wasip3",
        "config": {"Entrypoint": ["/probe.wasm"], "WorkingDir": "/"},
        "rootfs": {"type": "layers", "diff_ids": [layer["digest"]]}
    });
    let config = blob(
        &mut archive,
        "application/vnd.oci.image.config.v1+json",
        &serde_json::to_vec(&config)?,
    )?;
    let manifest = json!({"schemaVersion":2,"mediaType":MANIFEST,"config":config,"layers":[layer]});
    let mut desc = blob(&mut archive, MANIFEST, &serde_json::to_vec(&manifest)?)?;
    desc["platform"] = json!({"os":"wasip3","architecture":"wasm32"});
    desc["annotations"] =
        json!({"org.opencontainers.image.ref.name":name,"io.containerd.image.name":name});
    append(
        &mut archive,
        "index.json",
        0o644,
        &serde_json::to_vec(&json!({"schemaVersion":2,"manifests":[desc]}))?,
    )?;
    append(
        &mut archive,
        "oci-layout",
        0o644,
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )?;
    archive.finish()?;
    Ok(())
}

struct Layout(HashMap<PathBuf, Vec<u8>>);

impl Layout {
    fn open(path: &Path) -> Result<Self> {
        let mut files = HashMap::new();
        for entry in Archive::new(File::open(path)?).entries()? {
            let mut entry = entry?;
            if entry.header().entry_type().is_file() {
                let path = entry.path()?.into_owned();
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                files.insert(path.strip_prefix(".").unwrap_or(&path).to_owned(), data);
            }
        }
        Ok(Self(files))
    }
    fn read(&self, path: &str) -> Result<&[u8]> {
        self.0
            .get(Path::new(path))
            .map(Vec::as_slice)
            .with_context(|| format!("missing {path} in OCI archive"))
    }
    fn blob(&self, desc: &Value) -> Result<&[u8]> {
        let hash = field(desc, "digest")?
            .strip_prefix("sha256:")
            .context("expected sha256 digest")?;
        self.read(&format!("blobs/sha256/{hash}"))
    }
}

fn field<'a>(obj: &'a Value, key: &str) -> Result<&'a str> {
    obj[key]
        .as_str()
        .with_context(|| format!("missing string field {key}"))
}

struct Repository {
    url: Url,
    client: Client,
}

impl Repository {
    fn put_manifest(&self, reference: &str, media: &str, bytes: Vec<u8>) -> Result<()> {
        let url = self.url.join(&format!("manifests/{reference}"))?;
        self.client
            .put(url)
            .header(CONTENT_TYPE, media)
            .body(bytes)
            .send()?
            .error_for_status()?;
        Ok(())
    }

    fn upload(&self, desc: &Value, bytes: &[u8]) -> Result<()> {
        let response = self
            .client
            .post(self.url.join("blobs/uploads/")?)
            .body(Vec::new())
            .send()?
            .error_for_status()?;
        let location = response
            .headers()
            .get(LOCATION)
            .context("missing blob upload location")?
            .to_str()?;
        let mut url = response.url().join(location)?;
        url.query_pairs_mut()
            .append_pair("digest", field(desc, "digest")?);
        self.client
            .put(url)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(bytes.to_owned())
            .send()?
            .error_for_status()?;
        Ok(())
    }

    /// Unwrap exporter-created indexes and publish the selected manifest by digest.
    fn publish_archive(&self, path: &Path) -> Result<(Value, Vec<u8>)> {
        let layout = Layout::open(path)?;
        let mut index: Value = serde_json::from_slice(layout.read("index.json")?)?;
        let mut visited = HashSet::new();
        loop {
            let desc = index["manifests"].get(0).context("empty OCI index")?;
            let digest = field(desc, "digest")?;
            ensure!(visited.insert(digest.to_owned()), "cyclic OCI index");
            let bytes = layout.blob(desc)?;
            let parsed: Value = serde_json::from_slice(bytes)?;
            let media = field(desc, "mediaType")?;
            if parsed.get("manifests").is_some() {
                index = parsed;
                continue;
            }
            let config = &parsed["config"];
            let layers = parsed["layers"]
                .as_array()
                .context("missing image layers")?;
            for blob in std::iter::once(config).chain(layers) {
                self.upload(blob, layout.blob(blob)?)?;
            }
            self.put_manifest(digest, media, bytes.to_owned())?;
            let cfg: Value = serde_json::from_slice(layout.blob(config)?)?;
            let descriptor = json!({
                "digest": digest,
                "mediaType": media,
                "size": bytes.len(),
                "platform": {"os": field(&cfg, "os")?, "architecture": field(&cfg, "architecture")?}
            });
            return Ok((descriptor, bytes.to_owned()));
        }
    }
}

pub fn publish(wasm: &Path, native: &Path, mut base: Url) -> Result<()> {
    base.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("expected registry URL"))?
        .pop_if_empty()
        .extend(["v2", "p3-probe", ""]);
    let repo = Repository {
        url: base,
        client: Client::new(),
    };
    let (wasm, bytes) = repo.publish_archive(wasm)?;
    let (native, _) = repo.publish_archive(native)?;
    repo.put_manifest("single", field(&wasm, "mediaType")?, bytes)?;
    for (tag, manifests) in [("indexed", vec![&wasm]), ("mixed", vec![&native, &wasm])] {
        repo.put_manifest(
            tag,
            INDEX,
            serde_json::to_vec(
                &json!({"schemaVersion":2,"mediaType":INDEX,"manifests":manifests}),
            )?,
        )?;
    }
    println!("Published p3-probe:single, :indexed, :mixed");
    Ok(())
}
