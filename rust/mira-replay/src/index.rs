//! Indexing decisions, for comparison with Python.
use mira_core::{
    index::{
        Folder, Scope, Source, batches, conventions, describe, descriptions, folders, summaries,
        summarize,
    },
    inventory::packages,
    review::symbols::symbols,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    paths: Vec<String>,
    exclude: Vec<String>,
    files: Vec<(String, String)>,
    replies: Vec<String>,
    /// Summaries by path.
    indexed: BTreeMap<String, String>,
    described: String,
    conventions: Vec<BTreeMap<String, String>>,
    #[serde(default)]
    manifests: Vec<(String, String)>,
    /// Language and code.
    #[serde(default)]
    code: Vec<(String, String)>,
}

pub fn replay(sample: Sample) -> Result<Value, String> {
    let scope = Scope::new(&sample.exclude)?;
    let files: Vec<_> = sample
        .files
        .into_iter()
        .map(|(path, content)| Source { path, content })
        .collect();
    let replies: Vec<Vec<_>> = sample
        .replies
        .iter()
        .map(|reply| {
            let mut found = vec![];
            for file in summaries(reply, &files) {
                let external: Vec<_> = file
                    .external
                    .iter()
                    .map(|((kind, target), about)| (kind, target, about))
                    .collect();
                found.push(json!({"path":file.path,"language":file.language,
                    "summary":file.summary,"symbols":file.symbols,"imports":file.imports,
                    "calls":file.calls,"external":external}));
            }
            found
        })
        .collect();
    let groups = folders(&sample.indexed, None);
    let all: Vec<Folder> = groups.iter().flatten().cloned().collect();
    let prompt = |messages: Vec<mira_core::review::Message>| -> Vec<String> {
        messages.into_iter().map(|m| m.content).collect()
    };
    Ok(json!({
        "wanted": sample.paths.iter().filter(|p| scope.contains(p)).collect::<Vec<_>>(),
        "files": files.iter().map(|f| {
            (&f.path, f.lines(), f.is_trivial(), f.without_summary().language)
        }).collect::<Vec<_>>(),
        "prompt": prompt(summarize(&files)?),
        "replies": replies,
        "folders": groups.iter().map(|g| prompt(describe(g))).collect::<Vec<_>>(),
        "descriptions": descriptions(&sample.described, &all),
        "conventions": sample.conventions.iter().map(conventions).collect::<Vec<_>>(),
        "manifests": sample.manifests.iter().map(|(p, c)| packages(p, c)).collect::<Vec<_>>(),
        "symbols": sample.code.iter().map(|(l, c)| symbols(c, l)).collect::<Vec<_>>(),
        "batches": batches(files).iter()
            .map(|batch| batch.iter().map(|f| &f.path).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
    }))
}
