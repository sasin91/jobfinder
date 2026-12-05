//! What the Local AI registry (https://local.sybilsolutions.ai) measured on graphics cards:
//! models that loaded, chatted, reasoned, called tools, held their context and decoded at 15
//! tokens a second or more on a given card, each with how llama.cpp ran it. data.rs is its
//! snapshot, made by `cargo run --example local_ai_registry` (examples/local_ai_registry.rs);
//! nothing is fetched while the app runs, so this computer's card is never sent anywhere.
//!
//! The registry's own tests are not ours: they say a model runs well on a card, not that it
//! reads a CV or judges a match well. So JobFinder takes from it:
//! - the card's tested setups as a short list to try (shortlist), with their measured speed;
//! - its best pick for writing (best_for_writing), where a bigger model is worth waiting for;
//! - how a listed model is launched (launch): its KV cache types, flash attention and the
//!   card's environment (HSA_OVERRIDE_GFX_VERSION on AMD cards ROCm lacks kernels for).
//!
//! A card the registry hasn't tested gets an educated guess: the setups of the tested card
//! closest below it in memory, the same maker's first, that fit this card whole.

mod data;

use super::catalog::CatalogModel;
use super::gguf::GgufFile;
use super::hardware::{GIB, Gpu, GpuVendor, Inventory};
use super::model_choice::{self, Fit};

pub use data::SOURCE_COMMIT;

/// A graphics card the registry tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Card {
    pub id: &'static str,
    pub name: &'static str,
    /// Lower-case names without spaces the card is detected by ("rx7600xt").
    pub aliases: &'static [&'static str],
    pub vendor: GpuVendor,
    pub vram_gb: u32,
    pub bandwidth_gb_s: Option<u32>,
}

/// A model run on a card, as the registry tested it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Recipe {
    pub id: &'static str,
    pub card: &'static str,
    /// The model's name ("Qwen3.8-27B").
    pub model: &'static str,
    pub repo: &'static str,
    pub revision: &'static str,
    pub file: &'static str,
    pub bytes: u64,
    pub layers: u32,
    /// The Hugging Face repository's licence ("apache-2.0").
    pub licence: &'static str,
    /// The context it was tested with, in tokens.
    pub context: u32,
    pub cache_k: Option<&'static str>,
    pub cache_v: Option<&'static str>,
    pub flash_attn: Option<&'static str>,
    /// Environment the card needed.
    pub env: &'static [(&'static str, &'static str)],
    /// Measured decode and prompt speed, in tokens a second.
    pub decode_tps: Option<f32>,
    pub prefill_tps: Option<u32>,
    /// Whether it passed all six checks on the card itself (not a sibling card, not only load
    /// and chat).
    pub all_checks: bool,
    /// When, as YYYY-MM-DD.
    pub tested: &'static str,
}

/// Licences a model is recommended under without anyone reading its terms first.
const PERMISSIVE_LICENCES: &[&str] = &["apache-2.0", "mit", "bsd-2-clause", "bsd-3-clause"];

/// The registry's speed check: slower than this is not offered.
const MIN_DECODE_TPS: f32 = 15.0;

/// The most setups the short list offers.
pub const SHORTLIST_LENGTH: usize = 3;

impl Recipe {
    /// As the download catalog lists it.
    pub fn as_catalog_model(&self) -> CatalogModel {
        CatalogModel {
            repo: self.repo,
            revision: self.revision,
            file: self.file,
            label: self.model,
            bytes: self.bytes,
            layers: self.layers,
            fits_every_task: false,
        }
    }

    fn permissive(&self) -> bool {
        PERMISSIVE_LICENCES.contains(&self.licence)
    }

    fn fast_enough(&self) -> bool {
        self.decode_tps.is_some_and(|tps| tps >= MIN_DECODE_TPS)
    }
}

/// How this computer's card relates to the registry's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// The same card: its setups were tested on it.
    Same(&'static Card),
    /// An untested card: the closest tested one below it in memory.
    Like(&'static Card),
}

impl Match {
    pub fn card(self) -> &'static Card {
        match self {
            Match::Same(card) | Match::Like(card) => card,
        }
    }
}

/// A setup offered to this computer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick {
    pub recipe: &'static Recipe,
    pub card: Match,
}

impl Pick {
    /// What the model picker says of it: where and how fast it was measured.
    pub fn evidence(&self) -> String {
        let speed = self
            .recipe
            .decode_tps
            .map(|tps| format!(" at {tps:.0} tokens/s"))
            .unwrap_or_default();
        let card = self.card.card().name;
        match self.card {
            Match::Same(_) => format!("Tested on your {card}{speed} by the Local AI registry"),
            Match::Like(_) => format!("Tested on a similar card ({card}){speed} by the Local AI registry"),
        }
    }
}

/// The detected card's memory in whole gigabytes, as the registry names cards ("16gb").
fn vram_gb(gpu: &Gpu) -> u32 {
    u32::try_from((gpu.vram_bytes + GIB / 2) / GIB).unwrap_or(u32::MAX)
}

/// Lower-case letters and digits only, as the registry's aliases are written.
fn squashed(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The registry's card for gpu: by name and memory when it was tested, else the tested card
/// closest below it in memory (the same maker's first). None without a card or its memory.
pub fn card_for(gpu: &Gpu) -> Option<Match> {
    card_in(data::CARDS, data::RECIPES, gpu)
}

fn card_in(cards: &'static [Card], recipes: &'static [Recipe], gpu: &Gpu) -> Option<Match> {
    if gpu.vram_bytes == 0 {
        return None;
    }
    let gb = vram_gb(gpu);
    let name = squashed(&gpu.name);
    let same = cards
        .iter()
        .filter(|card| card.vendor == gpu.vendor && card.vram_gb.abs_diff(gb) <= 1)
        .filter_map(|card| {
            card.aliases
                .iter()
                .chain(std::iter::once(&card.name))
                .map(|alias| squashed(alias))
                .filter(|alias| !alias.is_empty() && name.contains(alias.as_str()))
                .map(|alias| alias.len())
                .max()
                .map(|longest| (card, longest))
        })
        .max_by_key(|(_, longest)| *longest)
        .map(|(card, _)| Match::Same(card));
    same.or_else(|| {
        cards
            .iter()
            .filter(|card| card.vram_gb <= gb && recipes.iter().any(|recipe| recipe.card == card.id))
            .max_by_key(|card| (card.vram_gb, card.vendor == gpu.vendor, card.bandwidth_gb_s))
            .map(Match::Like)
    })
}

/// The setups for this computer, best first: the card's own as the registry ranks them, or a
/// similar card's that fit this card whole, as JobFinder weighs them.
pub fn picks(inventory: &Inventory, card_usable: bool) -> Vec<Pick> {
    picks_in(data::CARDS, data::RECIPES, inventory, card_usable)
}

fn picks_in(cards: &'static [Card], recipes: &'static [Recipe], inventory: &Inventory, card_usable: bool) -> Vec<Pick> {
    let Some(card) = inventory
        .gpu
        .as_ref()
        .filter(|_| card_usable)
        .and_then(|gpu| card_in(cards, recipes, gpu))
    else {
        return Vec::new();
    };
    recipes
        .iter()
        .filter(|recipe| recipe.card == card.card().id && recipe.fast_enough())
        .filter(|recipe| match card {
            Match::Same(_) => true,
            Match::Like(_) => fits_whole(recipe, inventory),
        })
        .map(|recipe| Pick { recipe, card })
        .collect()
}

fn fits_whole(recipe: &Recipe, inventory: &Inventory) -> bool {
    let file = GgufFile {
        name: recipe.file.to_string(),
        path: recipe.file.into(),
        bytes: recipe.bytes,
        layers: Some(recipe.layers),
    };
    model_choice::fit(&file, inventory, true) == Fit::Gpu
}

/// The setups to try for this computer: the first few picks under a permissive licence, one
/// per model.
pub fn shortlist(inventory: &Inventory, card_usable: bool) -> Vec<Pick> {
    shortlist_of(picks(inventory, card_usable))
}

fn shortlist_of(picks: Vec<Pick>) -> Vec<Pick> {
    let mut seen = Vec::new();
    picks
        .into_iter()
        .filter(|pick| pick.recipe.permissive())
        .filter(|pick| {
            let new = !seen.contains(&pick.recipe.model);
            seen.push(pick.recipe.model);
            new
        })
        .take(SHORTLIST_LENGTH)
        .collect()
}

/// The registry's best for writing on this computer: its top pick that passed every check on
/// the card itself (or on the similar card) under a permissive licence.
pub fn best_for_writing(inventory: &Inventory, card_usable: bool) -> Option<Pick> {
    picks(inventory, card_usable)
        .into_iter()
        .find(|pick| pick.recipe.all_checks && pick.recipe.permissive())
}

/// Every model file the registry lists, for the download catalog: the first setup of each.
pub fn catalog_models() -> impl Iterator<Item = CatalogModel> {
    data::RECIPES
        .iter()
        .enumerate()
        .filter(|(index, recipe)| {
            !data::RECIPES[..*index]
                .iter()
                .any(|earlier| earlier.file == recipe.file)
        })
        .map(|(_, recipe)| recipe.as_catalog_model())
}

/// How llama-server runs a model on this computer, from the registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    pub arguments: Vec<String>,
    pub env: Vec<(&'static str, &'static str)>,
}

/// The registry's settings for model_file on this computer's card: the KV cache types and flash
/// attention of the model's tested setup (this card's, else any card's), and the environment the
/// card itself needed. Nothing for a model or card it hasn't tested.
pub fn launch(model_file: &str, inventory: &Inventory) -> Launch {
    launch_in(data::CARDS, data::RECIPES, model_file, inventory)
}

fn launch_in(cards: &'static [Card], recipes: &'static [Recipe], model_file: &str, inventory: &Inventory) -> Launch {
    let same = inventory
        .gpu
        .as_ref()
        .and_then(|gpu| card_in(cards, recipes, gpu))
        .and_then(|card| match card {
            Match::Same(card) => Some(card),
            Match::Like(_) => None,
        });
    let of_model = |recipe: &&Recipe| recipe.file.eq_ignore_ascii_case(model_file);
    let recipe = same
        .and_then(|card| recipes.iter().filter(of_model).find(|recipe| recipe.card == card.id))
        .or_else(|| recipes.iter().find(of_model));
    let mut arguments = Vec::new();
    if let Some(recipe) = recipe {
        for (flag, value) in [
            ("--cache-type-k", recipe.cache_k),
            ("--cache-type-v", recipe.cache_v),
            ("--flash-attn", recipe.flash_attn),
        ] {
            if let Some(value) = value {
                arguments.extend([flag.to_string(), value.to_string()]);
            }
        }
    }
    let mut env: Vec<(&'static str, &'static str)> = Vec::new();
    if let Some(card) = same {
        for pair in recipes
            .iter()
            .filter(|recipe| recipe.card == card.id)
            .flat_map(|recipe| recipe.env)
        {
            if !env.iter().any(|(key, _)| *key == pair.0) {
                env.push(*pair);
            }
        }
    }
    Launch { arguments, env }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARDS: &[Card] = &[
        Card {
            id: "rx-7600-xt-16gb",
            name: "AMD Radeon RX 7600 XT",
            aliases: &["rx7600xt"],
            vendor: GpuVendor::Amd,
            vram_gb: 16,
            bandwidth_gb_s: Some(288),
        },
        Card {
            id: "rtx-3060-12gb",
            name: "GeForce RTX 3060",
            aliases: &["rtx3060"],
            vendor: GpuVendor::Nvidia,
            vram_gb: 12,
            bandwidth_gb_s: Some(360),
        },
        Card {
            id: "rtx-a2000-laptop-8gb",
            name: "NVIDIA RTX A2000 8GB Laptop GPU",
            aliases: &["rtxa2000laptopgpu"],
            vendor: GpuVendor::Nvidia,
            vram_gb: 8,
            bandwidth_gb_s: None,
        },
    ];

    const fn recipe(card: &'static str, file: &'static str, gb_tenths: u64, licence: &'static str) -> Recipe {
        Recipe {
            id: file,
            card,
            model: file,
            repo: "someone/model-GGUF",
            revision: "abc",
            file,
            bytes: gb_tenths * 100_000_000,
            layers: 40,
            licence,
            context: 65536,
            cache_k: None,
            cache_v: None,
            flash_attn: Some("on"),
            env: &[],
            decode_tps: Some(30.0),
            prefill_tps: None,
            all_checks: true,
            tested: "2026-09-26",
        }
    }

    const RECIPES: &[Recipe] = &[
        Recipe {
            cache_k: Some("q8_0"),
            cache_v: Some("q4_0"),
            env: &[("HSA_OVERRIDE_GFX_VERSION", "11.0.0")],
            decode_tps: Some(17.8),
            ..recipe("rx-7600-xt-16gb", "big-27b.gguf", 98, "apache-2.0")
        },
        Recipe {
            all_checks: false,
            ..recipe("rx-7600-xt-16gb", "mid-9b.gguf", 57, "apache-2.0")
        },
        recipe("rtx-3060-12gb", "odd-licence.gguf", 50, "lfm1.0"),
        recipe("rtx-3060-12gb", "too-big-for-12.gguf", 98, "apache-2.0"),
        Recipe {
            decode_tps: Some(9.0),
            ..recipe("rtx-a2000-laptop-8gb", "slow.gguf", 20, "mit")
        },
        recipe("rtx-a2000-laptop-8gb", "small.gguf", 30, "mit"),
    ];

    fn computer(name: &str, vendor: GpuVendor, vram_gib: u64) -> Inventory {
        Inventory {
            memory_bytes: 32 * GIB,
            gpu: Some(Gpu {
                name: name.to_string(),
                vendor,
                vram_bytes: vram_gib * GIB,
            }),
        }
    }

    fn files(picks: &[Pick]) -> Vec<&'static str> {
        picks.iter().map(|pick| pick.recipe.file).collect()
    }

    #[test]
    fn a_tested_card_is_found_by_its_name_and_memory() {
        let gpu = computer("AMD Radeon RX 7600 XT", GpuVendor::Amd, 16).gpu.unwrap();
        assert_eq!(card_in(CARDS, RECIPES, &gpu), Some(Match::Same(&CARDS[0])));
        let nvidia_smi = computer("NVIDIA GeForce RTX 3060", GpuVendor::Nvidia, 12).gpu.unwrap();
        assert_eq!(card_in(CARDS, RECIPES, &nvidia_smi), Some(Match::Same(&CARDS[1])));
    }

    #[test]
    fn an_untested_card_is_likened_to_the_closest_tested_card_below_it() {
        // The 8 GB RX 7600 is not the 16 GB XT, though its name holds no "xt" to tell them by.
        let rx_7600 = computer("AMD Radeon RX 7600", GpuVendor::Amd, 8).gpu.unwrap();
        assert_eq!(card_in(CARDS, RECIPES, &rx_7600), Some(Match::Like(&CARDS[2])));
        // Linux without product_name names the card by its folder only.
        let unnamed = computer("Amd graphics (card1)", GpuVendor::Amd, 16).gpu.unwrap();
        assert_eq!(card_in(CARDS, RECIPES, &unnamed), Some(Match::Like(&CARDS[0])));
        let tiny = computer("Old card", GpuVendor::Nvidia, 4).gpu.unwrap();
        assert_eq!(card_in(CARDS, RECIPES, &tiny), None);
        let unknown_memory = computer("AMD Radeon RX 7600 XT", GpuVendor::Amd, 0).gpu.unwrap();
        assert_eq!(card_in(CARDS, RECIPES, &unknown_memory), None);
    }

    #[test]
    fn the_short_list_is_the_cards_own_setups_or_a_similar_cards_that_fit_whole() {
        let xt = computer("AMD Radeon RX 7600 XT", GpuVendor::Amd, 16);
        assert_eq!(
            files(&picks_in(CARDS, RECIPES, &xt, true)),
            ["big-27b.gguf", "mid-9b.gguf"]
        );
        assert!(picks_in(CARDS, RECIPES, &xt, false).is_empty());
        // A 12 GB card that isn't a 3060 gets the 3060's setups that fit it whole; a 9.8 GB
        // file doesn't, once the context and the desktop have their share.
        let other_12 = computer("Some 12 GB card", GpuVendor::Nvidia, 12);
        assert_eq!(files(&picks_in(CARDS, RECIPES, &other_12, true)), ["odd-licence.gguf"]);
        // Slower than the registry's speed check is never offered.
        let laptop = computer("NVIDIA RTX A2000 8GB Laptop GPU", GpuVendor::Nvidia, 8);
        assert_eq!(files(&picks_in(CARDS, RECIPES, &laptop, true)), ["small.gguf"]);
        // The short list is permissively licensed, one setup per model.
        let twice = Recipe {
            file: "big-27b-q4_0.gguf",
            ..RECIPES[0]
        };
        let leaked: &'static [Recipe] = Box::leak(Box::new([RECIPES[0], twice, RECIPES[1], RECIPES[2]]));
        let card = Match::Same(&CARDS[0]);
        let picks = leaked.iter().map(|recipe| Pick { recipe, card }).collect();
        assert_eq!(files(&shortlist_of(picks)), ["big-27b.gguf", "mid-9b.gguf"]);
    }

    #[test]
    fn the_writing_pick_passed_every_check_under_a_permissive_licence() {
        let best = |inventory: &Inventory| {
            picks_in(CARDS, RECIPES, inventory, true)
                .into_iter()
                .find(|pick| pick.recipe.all_checks && pick.recipe.permissive())
                .map(|pick| pick.recipe.file)
        };
        assert_eq!(
            best(&computer("AMD Radeon RX 7600 XT", GpuVendor::Amd, 16)),
            Some("big-27b.gguf")
        );
        assert_eq!(best(&computer("Some 12 GB card", GpuVendor::Nvidia, 12)), None);
    }

    #[test]
    fn a_tested_model_runs_with_its_cache_settings_and_the_cards_environment() {
        let xt = computer("AMD Radeon RX 7600 XT", GpuVendor::Amd, 16);
        let on_the_card = launch_in(CARDS, RECIPES, "big-27b.gguf", &xt);
        assert_eq!(
            on_the_card.arguments,
            ["--cache-type-k", "q8_0", "--cache-type-v", "q4_0", "--flash-attn", "on"]
        );
        assert_eq!(on_the_card.env, [("HSA_OVERRIDE_GFX_VERSION", "11.0.0")]);
        // Any model on the card gets the card's environment; an unlisted one no flags.
        let other_model = launch_in(CARDS, RECIPES, "Qwen3-4B-Q4_K_M.gguf", &xt);
        assert!(other_model.arguments.is_empty());
        assert_eq!(other_model.env, [("HSA_OVERRIDE_GFX_VERSION", "11.0.0")]);
        // A similar card's environment is not this card's.
        let rx_7600 = computer("AMD Radeon RX 7600", GpuVendor::Amd, 8);
        let elsewhere = launch_in(CARDS, RECIPES, "big-27b.gguf", &rx_7600);
        assert_eq!(elsewhere.arguments.len(), 6);
        assert!(elsewhere.env.is_empty());
    }

    #[test]
    fn the_snapshot_is_whole() {
        assert!(!data::RECIPES.is_empty());
        for recipe in data::RECIPES {
            assert!(data::CARDS.iter().any(|card| card.id == recipe.card), "{}", recipe.id);
            assert!(
                recipe.file.ends_with(".gguf") && recipe.bytes > 0 && recipe.layers > 0,
                "{}",
                recipe.id
            );
        }
        let xt = computer("AMD Radeon RX 7600 XT", GpuVendor::Amd, 16);
        assert_eq!(
            best_for_writing(&xt, true).map(|pick| pick.recipe.model),
            Some("Qwen3.8-27B")
        );
    }
}
