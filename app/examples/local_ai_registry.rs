//! Turns the Local AI registry's tested llama.cpp setups into src/llama/registry/data.rs.
//!
//! The registry (https://github.com/sybil-solutions/local-ai-registry, MIT, by 0xSero) records,
//! for each graphics card, models that passed six checks there: load, chat, reasoning, tools,
//! context and speed (15 tok/s or more). JobFinder keeps the part it can run: setups on one card
//! with ggml-org's own llama.cpp image and one GGUF file that fits the card whole, one per model
//! file on each card. Hugging Face gives each file's size, its layer count (from the GGUF header,
//! read by the app's own llama::gguf) and its repository's licence.
//!
//! ```sh
//! git clone --depth 1 https://github.com/sybil-solutions/local-ai-registry /tmp/registry
//! cargo run --example local_ai_registry -- /tmp/registry
//! ```
//!
//! It reads public pages and sends nothing about this computer.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use jobfinder::llama::gguf;
use serde_json::Value;

/// Only setups run by ggml-org's own llama.cpp, which the app's llama-server is.
const UPSTREAM_IMAGE: &str = "ghcr.io/ggml-org/llama.cpp";

/// The registry's vendors JobFinder runs on, as llama::hardware::GpuVendor names them.
const VENDORS: &[(&str, &str)] = &[("nvidia", "Nvidia"), ("amd", "Amd"), ("intel", "Intel")];

/// Only this environment variable is about the card rather than the registry's containers.
const KEPT_ENV: &[&str] = &["HSA_OVERRIDE_GFX_VERSION"];

/// The bytes of a GGUF file read for its header's layer count.
const HEADER_BYTES: usize = 8 << 20;

/// A file smaller than this is not the model (a draft head, a projector).
const MIN_MODEL_BYTES: u64 = 500_000_000;

const GIB: u64 = 1024 * 1024 * 1024;

const USER_AGENT: &str = "jobfinder-registry-snapshot";

/// The six checks a setup passes in full.
const ALL_CHECKS: &[&str] = &["load", "chat", "reasoning", "tools", "context", "speed"];

/// One setup, as data.rs writes it.
struct Row {
    id: String,
    card: String,
    model: String,
    repo: String,
    revision: String,
    file: String,
    bytes: u64,
    layers: u64,
    licence: String,
    context: u64,
    cache_k: Option<String>,
    cache_v: Option<String>,
    flash_attn: Option<String>,
    env: Vec<(String, String)>,
    decode: Option<f64>,
    prefill: Option<u64>,
    all_checks: bool,
    tested: String,
}

/// A setup that passed the filters, before Hugging Face is asked about its file.
struct Candidate<'a> {
    id: &'a str,
    recipe: &'a Value,
    repo: String,
    revision: String,
    file: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    let Some(registry) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: cargo run --example local_ai_registry -- <local-ai-registry clone>");
        return ExitCode::FAILURE;
    };
    match run(&registry).await {
        Ok(said) => {
            println!("{said}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

async fn run(registry: &Path) -> Result<String, String> {
    let catalog_path = registry.join("dist").join("catalog.json");
    let catalog: Value = serde_json::from_str(
        &std::fs::read_to_string(&catalog_path).map_err(|e| format!("{}: {e}", catalog_path.display()))?,
    )
    .map_err(|e| format!("{}: {e}", catalog_path.display()))?;
    let commit = git_head(registry)?;
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| e.to_string())?;

    let recipes = catalog["recipes"].as_object().ok_or("catalog.json has no recipes")?;
    let candidates: Vec<Candidate> = recipes
        .iter()
        .filter_map(|(id, recipe)| candidate(id, recipe))
        .collect();

    let mut hubs: HashMap<(String, String), Result<Value, String>> = HashMap::new();
    let mut layers: HashMap<(String, String, String), Option<u64>> = HashMap::new();
    let mut rows = Vec::new();
    for candidate in &candidates {
        let (repo, revision, file) = (&candidate.repo, &candidate.revision, &candidate.file);
        let key = (repo.clone(), revision.clone());
        if !hubs.contains_key(&key) {
            hubs.insert(key.clone(), hub(&client, repo, revision).await);
        }
        let info = match &hubs[&key] {
            Ok(info) => info,
            Err(why) => {
                eprintln!("skip {}: {repo}@{revision}: {why}", candidate.id);
                continue;
            }
        };
        if info["gated"].as_bool().unwrap_or(false) || info["gated"].is_string() {
            eprintln!("skip {}: {repo} is gated", candidate.id);
            continue;
        }
        let size = info["siblings"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|sibling| sibling["rfilename"].as_str() == Some(file))
            .and_then(|sibling| sibling["size"].as_u64());
        let Some(size) = size.filter(|size| *size > 0) else {
            eprintln!("skip {}: {file} not in {repo}@{revision}", candidate.id);
            continue;
        };
        let file_key = (repo.clone(), revision.clone(), file.clone());
        if !layers.contains_key(&file_key) {
            let count = block_count(&client, repo, revision, file).await.unwrap_or_else(|why| {
                eprintln!("{file}: {why}");
                None
            });
            layers.insert(file_key.clone(), count);
        }
        let Some(layer_count) = layers[&file_key] else {
            eprintln!("skip {}: no block_count in {file}", candidate.id);
            continue;
        };
        rows.push(row(&catalog, candidate, info, size, layer_count));
    }

    rows.sort_by(|a, b| rank(&catalog, a).cmp(&rank(&catalog, b)).then_with(|| a.id.cmp(&b.id)));
    let mut seen = BTreeSet::new();
    rows.retain(|row| {
        let vram = catalog["cards"][&row.card]["vram_gb"].as_u64().unwrap_or(0) * GIB;
        row.bytes < vram && row.bytes >= MIN_MODEL_BYTES && seen.insert((row.card.clone(), row.file.clone()))
    });

    let source = rust_source(&catalog, &commit, &rows);
    let here = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("llama")
        .join("registry");
    std::fs::create_dir_all(&here).map_err(|e| format!("{}: {e}", here.display()))?;
    std::fs::write(here.join("data.rs"), source).map_err(|e| format!("data.rs: {e}"))?;
    std::fs::copy(registry.join("LICENSE"), here.join("LICENSE")).map_err(|e| format!("LICENSE: {e}"))?;
    let cards: BTreeSet<_> = rows.iter().map(|row| &row.card).collect();
    Ok(format!(
        "{} setups on {} cards -> src/llama/registry/data.rs",
        rows.len(),
        cards.len()
    ))
}

fn git_head(registry: &Path) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(registry)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !output.status.success() {
        return Err(format!("{} is not a git clone", registry.display()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The recipe as JobFinder can run it: one card, ggml-org's llama.cpp image, one whole GGUF file,
/// not withdrawn, on a vendor's card JobFinder runs on.
fn candidate<'a>(id: &'a str, recipe: &'a Value) -> Option<Candidate<'a>> {
    let launch = &recipe["launch"];
    let vendor = id.split('/').next()?;
    let proof = &recipe["proof"][0];
    let files: Vec<(String, String, String)> = launch["weights"]
        .as_array()?
        .iter()
        .filter(|weights| weights.is_object())
        .flat_map(|weights| {
            let repo = weights["repo"].as_str().unwrap_or_default().to_string();
            let revision = weights["revision"].as_str().unwrap_or_default().to_string();
            weights["files"]
                .as_str()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|name| name.ends_with(".gguf") && !name.to_lowercase().contains("mmproj"))
                .map(|name| (repo.clone(), revision.clone(), name.to_string()))
                .collect::<Vec<_>>()
        })
        .collect();
    let runs_here = VENDORS.iter().any(|(name, _)| *name == vendor)
        && launch["image"]
            .as_str()
            .is_some_and(|image| image.starts_with(UPSTREAM_IMAGE))
        && launch["cards"].as_u64() == Some(1)
        && !proof["withdrawn"].as_bool().unwrap_or(false)
        && files.len() == 1
        && !files[0].2.contains("-of-");
    let (repo, revision, file) = files.into_iter().next().filter(|_| runs_here)?;
    Some(Candidate {
        id,
        recipe,
        repo,
        revision,
        file,
    })
}

/// The repository at revision, with its files' sizes.
async fn hub(client: &reqwest::Client, repo: &str, revision: &str) -> Result<Value, String> {
    let url = format!("https://huggingface.co/api/models/{repo}/revision/{revision}?blobs=true");
    let response = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    response.json().await.map_err(|e| e.to_string())
}

/// The layer count in the file's GGUF header, read from its first HEADER_BYTES.
async fn block_count(client: &reqwest::Client, repo: &str, revision: &str, file: &str) -> Result<Option<u64>, String> {
    let url = format!("https://huggingface.co/{repo}/resolve/{revision}/{file}");
    let response = client
        .get(&url)
        .header(reqwest::header::RANGE, format!("bytes=0-{}", HEADER_BYTES - 1))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let bytes = response.bytes().await.map_err(|e| e.to_string())?;
    let mut header = Cursor::new(bytes.to_vec());
    gguf::layer_count(&mut header)
        .map(|count| count.map(u64::from))
        .map_err(|e| e.to_string())
}

/// The value after flag in args, as llama-server is given it.
fn flag(args: &[Value], name: &str) -> Option<String> {
    let at = args.iter().position(|arg| arg.as_str() == Some(name))?;
    args.get(at + 1)?.as_str().map(str::to_string)
}

fn row(catalog: &Value, candidate: &Candidate, info: &Value, bytes: u64, layers: u64) -> Row {
    let recipe = candidate.recipe;
    let launch = &recipe["launch"];
    let args = launch["args"].as_array().cloned().unwrap_or_default();
    let proof = &recipe["proof"][0];
    let card_data = &info["cardData"];
    let licence = match (&card_data["license_name"], &card_data["license"]) {
        (Value::String(name), _) => name.clone(),
        (_, Value::String(licence)) => licence.clone(),
        (_, Value::Array(licences)) => licences.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        _ => "unknown".to_string(),
    };
    let model_id = recipe["model"].as_str().unwrap_or_default();
    let gates: BTreeSet<&str> = proof["gates"].as_str().unwrap_or_default().split_whitespace().collect();
    Row {
        id: candidate.id.to_string(),
        card: recipe["card"].as_str().unwrap_or_default().to_string(),
        model: catalog["models"][model_id]["name"]
            .as_str()
            .unwrap_or(model_id)
            .to_string(),
        repo: candidate.repo.clone(),
        revision: candidate.revision.clone(),
        file: candidate.file.clone(),
        bytes,
        layers,
        licence,
        context: launch["ctx"].as_u64().unwrap_or(0),
        cache_k: flag(&args, "--cache-type-k"),
        cache_v: flag(&args, "--cache-type-v"),
        flash_attn: flag(&args, "--flash-attn"),
        env: launch["env"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| KEPT_ENV.contains(&key.as_str()))
            .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
            .collect(),
        decode: proof["tps"].as_f64(),
        prefill: proof["prefill"].as_f64().map(|tps| tps as u64),
        all_checks: ALL_CHECKS.iter().all(|check| gates.contains(check)) && !proof["proxy"].as_bool().unwrap_or(false),
        tested: proof["at"].as_str().unwrap_or_default().to_string(),
    }
}

/// Where a setup stands on its card: the registry's own picks for one card first, in its order,
/// then those that passed every check, then the biggest.
fn rank(catalog: &Value, row: &Row) -> (String, usize, bool, std::cmp::Reverse<u64>) {
    let card = &catalog["cards"][&row.card];
    let one_card = card["setups"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|setup| setup["cards"].as_u64() == Some(1))
        .map(|setup| &setup["picks"]);
    let picks: Vec<&str> = one_card
        .unwrap_or(&card["picks"])
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let pick = picks.iter().position(|id| *id == row.id).unwrap_or(picks.len());
    (row.card.clone(), pick, !row.all_checks, std::cmp::Reverse(row.bytes))
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).expect("a string is JSON")
}

fn optional(value: &Option<String>) -> String {
    value
        .as_deref()
        .map_or_else(|| "None".to_string(), |value| format!("Some({})", quoted(value)))
}

fn rust_source(catalog: &Value, commit: &str, rows: &[Row]) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "//! Generated by `cargo run --example local_ai_registry` from sybil-solutions/local-ai-registry\n\
         //! at {commit}. Do not edit; run it again.\n\
         //!\n\
         //! The registry's data is MIT-licensed, copyright (c) 2026 0xSero: see LICENSE beside this file.\n\
         //! Each model keeps its own licence (`licence`, from its Hugging Face repository).\n\
         \n\
         use super::{{Card, Recipe}};\n\
         use crate::llama::hardware::GpuVendor;\n\
         \n\
         /// The registry commit this was made from.\n\
         pub const SOURCE_COMMIT: &str = {};\n\
         \n\
         /// The cards with a setup JobFinder can run, by id.\n\
         pub const CARDS: &[Card] = &[\n",
        quoted(commit)
    );
    let cards: BTreeMap<&str, &Value> = rows
        .iter()
        .map(|row| (row.card.as_str(), &catalog["cards"][&row.card]))
        .collect();
    for (id, card) in cards {
        let aliases: Vec<String> = card["match"]["names"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(quoted)
            .collect();
        let vendor = VENDORS
            .iter()
            .find(|(name, _)| card["vendor"].as_str() == Some(name))
            .map_or("Other", |(_, variant)| variant);
        let bandwidth = card["bandwidth_gb_s"]
            .as_f64()
            .map_or_else(|| "None".to_string(), |gb_s| format!("Some({})", gb_s as u64));
        let _ = writeln!(
            out,
            "    Card {{ id: {}, name: {}, aliases: &[{}], vendor: GpuVendor::{vendor}, vram_gb: {}, bandwidth_gb_s: {bandwidth} }},",
            quoted(id),
            quoted(card["name"].as_str().unwrap_or(id)),
            aliases.join(", "),
            card["vram_gb"].as_u64().unwrap_or(0),
        );
    }
    out.push_str("];\n\n/// The setups, by card, each card's best first (the registry's own picks lead).\npub const RECIPES: &[Recipe] = &[\n");
    for row in rows {
        let env: Vec<String> = row
            .env
            .iter()
            .map(|(key, value)| format!("({}, {})", quoted(key), quoted(value)))
            .collect();
        let decode = row
            .decode
            .map_or_else(|| "None".to_string(), |tps| format!("Some({tps:.1})"));
        let prefill = row
            .prefill
            .map_or_else(|| "None".to_string(), |tps| format!("Some({tps})"));
        let _ = writeln!(
            out,
            "    Recipe {{ id: {}, card: {}, model: {}, repo: {}, revision: {}, file: {}, bytes: {}, layers: {}, licence: {}, \
             context: {}, cache_k: {}, cache_v: {}, flash_attn: {}, env: &[{}], decode_tps: {decode}, prefill_tps: {prefill}, \
             all_checks: {}, tested: {} }},",
            quoted(&row.id),
            quoted(&row.card),
            quoted(&row.model),
            quoted(&row.repo),
            quoted(&row.revision),
            quoted(&row.file),
            row.bytes,
            row.layers,
            quoted(&row.licence),
            row.context,
            optional(&row.cache_k),
            optional(&row.cache_v),
            optional(&row.flash_attn),
            env.join(", "),
            row.all_checks,
            quoted(&row.tested),
        );
    }
    out.push_str("];\n");
    out
}
