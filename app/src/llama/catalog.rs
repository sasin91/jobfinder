//! The download catalog includes general-purpose defaults and candidates for individual tasks.
//! Ministral 3 8B is the default for CV reading and judging, Gemma 4 E4B for reading Danish job
//! posts and writing/polishing applications, and Granite 4.1 3B for application form answers.
//! Hardware fit is estimated before download using the file size listed on Hugging Face.

use std::path::Path;

use super::gguf::GgufFile;

/// Bytes in a decimal gigabyte, which Hugging Face lists file sizes in.
const GB: u64 = 1_000_000_000;

/// A model to download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogModel {
    /// The Hugging Face repository.
    pub repo: &'static str,
    /// The repository's commit or branch the file is downloaded from.
    pub revision: &'static str,
    /// The file in it, which is also its name in the models folder.
    pub file: &'static str,
    /// What the wizard calls it.
    pub label: &'static str,
    /// Its size as Hugging Face lists it, in bytes.
    pub bytes: u64,
    /// Its transformer layers (its config.json num_hidden_layers).
    pub layers: u32,
    /// Whether the wizard may recommend it by how it fits this computer, as the one model every
    /// task runs on; false for a model the user picks for a task by hand.
    pub fits_every_task: bool,
}

impl CatalogModel {
    /// Where it downloads from.
    pub fn url(&self) -> String {
        format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            self.repo, self.revision, self.file
        )
    }

    /// As the weighing sees it before it is downloaded.
    pub fn as_gguf(&self, models_folder: &Path) -> GgufFile {
        GgufFile {
            name: self.file.to_string(),
            path: models_folder.join(self.file),
            bytes: self.bytes,
            layers: Some(self.layers),
        }
    }
}

/// Qwen3 4B's file: legacy compact fallback; discouraged in favor of Ministral 3 8B.
pub const QWEN3_4B: &str = "Qwen3-4B-Q4_K_M.gguf";

/// Gemma 4 E4B's file: default for reading job posts and writing/polishing applications.
pub const GEMMA_4_E4B: &str = "gemma-4-E4B-it-Q4_K_M.gguf";
/// IBM's official Q4_K_M artifact; form-answer default confirmed by user experience.
pub const GRANITE_4_1_3B: &str = "granite-4.1-3b-Q4_K_M.gguf";
/// Swiss AI Apertus v1.5 8B text-only Q4_K_M conversion (262k context); EU writing alternative.
pub const APERTUS_V1_5_8B: &str = "apertus-v1.5-8b-text-q4_k_m.gguf";
/// Mistral AI Ministral 3 8B Instruct 2512 Q4_K_M; EU-trained default for CV reading and judging.
pub const MINISTRAL_3_8B: &str = "Ministral-3-8B-Instruct-2512-Q4_K_M.gguf";

/// The models offered, smallest first.
pub const MODELS: [CatalogModel; 10] = [
    CatalogModel {
        repo: "Qwen/Qwen3-1.7B-GGUF",
        revision: "main",
        file: "Qwen3-1.7B-Q8_0.gguf",
        label: "Qwen3 1.7B: small and quick, for a computer without a graphics card",
        // 1.83 GB.
        bytes: 183 * GB / 100,
        layers: 28,
        fits_every_task: true,
    },
    CatalogModel {
        repo: "ibm-granite/granite-4.1-3b-GGUF",
        revision: "main",
        file: GRANITE_4_1_3B,
        label: "IBM Granite 4.1 3B: compact candidate for application form answers",
        bytes: 2_099_501_664,
        layers: 40,
        fits_every_task: false,
    },
    CatalogModel {
        repo: "Qwen/Qwen3-4B-GGUF",
        revision: "main",
        file: QWEN3_4B,
        label: "Qwen3 4B: small legacy fallback; discouraged in favor of Ministral 3 8B",
        // 2.5 GB.
        bytes: 25 * GB / 10,
        layers: 36,
        fits_every_task: false,
    },
    CatalogModel {
        repo: "unsloth/gemma-4-E4B-it-GGUF",
        revision: "main",
        file: GEMMA_4_E4B,
        label: "Gemma 4 E4B: default for reading job posts and writing/polishing applications",
        // 4.98 GB.
        bytes: 4_977_171_584,
        layers: 42,
        fits_every_task: false,
    },
    CatalogModel {
        repo: "Qwen/Qwen3-8B-GGUF",
        revision: "main",
        file: "Qwen3-8B-Q4_K_M.gguf",
        label: "Qwen3 8B: legacy alternative; weaker Danish writing than Gemma 4 E4B",
        // 5.03 GB.
        bytes: 503 * GB / 100,
        layers: 36,
        fits_every_task: false,
    },
    CatalogModel {
        repo: "Colby/apertus-v1.5-8b-text-Q4_K_M-GGUF",
        revision: "main",
        file: APERTUS_V1_5_8B,
        label: "Apertus v1.5 8B: EU-trained writing alternative for applications and résumés",
        // 5.06 GB.
        bytes: 5_059_027_136,
        layers: 32,
        fits_every_task: false,
    },
    CatalogModel {
        repo: "mistralai/Ministral-3-8B-Instruct-2512-GGUF",
        revision: "main",
        file: MINISTRAL_3_8B,
        label: "Ministral 3 8B: EU-trained default for CV reading and judging",
        // 5.20 GB.
        bytes: 5_198_911_904,
        layers: 34,
        fits_every_task: true,
    },
    CatalogModel {
        repo: "mradermacher/munin-qwen3.5-9B-GGUF",
        revision: "main",
        file: "munin-qwen3.5-9B.Q4_K_M.gguf",
        label: "Munin Qwen3.5 9B: Danish-tuned writing candidate; needs more memory",
        // 5.78 GB.
        bytes: 5_780_090_944,
        layers: 32,
        fits_every_task: false,
    },
    CatalogModel {
        repo: "ConwayResearch/Underdog-Saluki-27B-1.0",
        revision: "main",
        file: "Underdog-Saluki-27B-1.0-IQ2-mix.gguf",
        label: "Underdog Saluki 27B IQ2: candidate for judging matches",
        bytes: 7_898_369_152,
        layers: 64,
        fits_every_task: false,
    },
    CatalogModel {
        repo: "Qwen/Qwen3-14B-GGUF",
        revision: "main",
        file: "Qwen3-14B-Q4_K_M.gguf",
        label: "Qwen3 14B: larger alternative; evaluate before switching",
        // 9.0 GB.
        bytes: 90 * GB / 10,
        layers: 40,
        fits_every_task: true,
    },
];

/// The smallest catalog model whose answers are good enough for the AI match and the writing.
/// A computer that can only run smaller ones on its graphics card is pointed to an OpenAI or
/// Claude key instead.
pub const SMALLEST_GOOD_MODEL: &str = MINISTRAL_3_8B;

/// Whether model is evaluated and good enough for general local use.
pub fn is_good_enough(model: &CatalogModel) -> bool {
    // An explicit quality allowlist: parameter count or file size is not evidence.
    matches!(
        model.file,
        GEMMA_4_E4B
            | "Qwen3-8B-Q4_K_M.gguf"
            | APERTUS_V1_5_8B
            | MINISTRAL_3_8B
            | "munin-qwen3.5-9B.Q4_K_M.gguf"
            | "Qwen3-14B-Q4_K_M.gguf"
    )
}

/// The catalog model with this file name.
/// The catalog's model with this file name, or a model the Local AI registry tested on a
/// graphics card (registry::catalog_models).
pub fn find(file: &str) -> Option<CatalogModel> {
    MODELS
        .iter()
        .copied()
        .find(|model| model.file == file)
        .or_else(|| super::registry::catalog_models().find(|model| model.file == file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_downloads_from_its_repository() {
        assert_eq!(
            find("Qwen3-8B-Q4_K_M.gguf").unwrap().url(),
            "https://huggingface.co/Qwen/Qwen3-8B-GGUF/resolve/main/Qwen3-8B-Q4_K_M.gguf"
        );
        assert_eq!(
            find(APERTUS_V1_5_8B).unwrap().url(),
            "https://huggingface.co/Colby/apertus-v1.5-8b-text-Q4_K_M-GGUF/resolve/main/apertus-v1.5-8b-text-q4_k_m.gguf"
        );
        assert_eq!(
            find(MINISTRAL_3_8B).unwrap().url(),
            "https://huggingface.co/mistralai/Ministral-3-8B-Instruct-2512-GGUF/resolve/main/Ministral-3-8B-Instruct-2512-Q4_K_M.gguf"
        );
        assert_eq!(find("nonsense.gguf"), None);
    }

    #[test]
    fn only_evaluated_models_are_good_enough() {
        let good: Vec<bool> = MODELS.iter().map(is_good_enough).collect();
        assert_eq!(
            good,
            [false, false, false, true, true, true, true, true, false, true]
        );
    }
}
