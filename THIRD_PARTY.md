# Licences

JobFinder is under the BSD 2-Clause licence ([LICENSE](LICENSE)). These parts of the repository,
and of the built `jobfinder.exe`, come from others and keep their own licences:

| Part | Where | Licence |
| --- | --- | --- |
| `laya-server/`, the Rust port of Convai Innovations' [laya](https://huggingface.co/convaiinnovations/laya) 0.4.0 | built into the app | Apache-2.0 ([laya-server/LICENSE](laya-server/LICENSE)) |
| Laya's model weights (`laya.onnx`, exported from the English checkpoint) | not in the repository; you export them | the checkpoint's own licence on Hugging Face |
| Trongate MX (`assets/js/trongate-mx.min.js`), from the [Trongate framework](https://github.com/trongate/trongate-framework), copyright (c) 2019 Dave Connelly | built into the app | MIT |
| The Danish postcodes (`assets/danish_postcodes.json`): PostNord's list, via the npm package [dk-postals](https://github.com/DanielZambelli/dk-postals) 1.0.0, copyright Daniel Zambelli | built into the app | ISC |
| Figtree and Bricolage Grotesque (`assets/fonts`), from [Google Fonts](https://fonts.google.com), the window's and the phone app's fonts | built into the app, and the phone app (`mobile/android/app/src/main/res/font`) | SIL Open Font License 1.1 ([OFL-Figtree.txt](assets/fonts/OFL-Figtree.txt), [OFL-BricolageGrotesque.txt](assets/fonts/OFL-BricolageGrotesque.txt)) |
| Figtree, Bricolage Grotesque and Caveat (`site/fonts`, subset to woff2), from [Google Fonts](https://fonts.google.com), the web page's fonts | served with the web page | SIL Open Font License 1.1 ([site/fonts](site/fonts)) |
| DejaVu Sans 2.37 (`assets/fonts`) | built into the app, and into the PDFs | Bitstream Vera / DejaVu ([assets/fonts/LICENSE](assets/fonts/LICENSE)) |
| The Rust crates in `Cargo.lock` | built into the app | each crate's own (`cargo metadata` lists them) |
| The Local AI registry's tested llama.cpp setups (`app/src/llama/registry/data.rs`, made by `cargo run --example local_ai_registry`) from [sybil-solutions/local-ai-registry](https://github.com/sybil-solutions/local-ai-registry), copyright (c) 2026 0xSero, with file sizes, layer counts and licences from Hugging Face | built into the app | MIT ([app/src/llama/registry/LICENSE](app/src/llama/registry/LICENSE)) |
| llama.cpp and the GGUF models | downloaded by the app, never shipped | MIT; each model's own licence (the registry's models are recommended only under Apache-2.0, MIT or BSD) |

The taxonomy (`assets/taxonomy/index.json`) is not covered by JobFinder's licence yet. It was
merged in sasin91/recruiter from the skills, roles and titles of two earlier systems (a legacy
app's `roles_and_skills.sql`, and a legacy parser API's `skills.txt`, `jobrole.csv` and
`skills_cons.json`), which came from the author's former employer. Where that data was first
sourced, and under what terms, is not known.
