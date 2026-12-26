//! Lets the model read and search the repository at the reviewed commit.
use crate::{fetch::Snapshot, git::Branch, github::Target};
use futures_util::future::join_all;
use mira_core::review::{
    Config, Plan,
    tools::{Search, clean, missing, window},
};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

/// Files read at once by a search.
const READS: usize = 8;

pub(crate) enum Source<'a> {
    Github(&'a Target<'a>),
    Branch(&'a Branch),
}

type Content = Option<Arc<str>>;

/// Shared by all requests of a review, so that each file is only read once.
pub(crate) struct Tools<'a> {
    source: Source<'a>,
    changed: Vec<String>,
    /// How often the model may ask for something.
    pub turns: usize,
    /// Whether the security pass may use them too.
    pub security: bool,
    /// Characters of a whole conversation.
    pub room: usize,
    tree: OnceCell<BTreeSet<String>>,
    files: Mutex<HashMap<String, Content>>,
}

impl<'a> Tools<'a> {
    pub fn new(source: Source<'a>, config: &Config, plan: &Plan) -> Option<Self> {
        let changed = plan.changed().to_vec();
        (config.review.agentic_tools && !changed.is_empty()).then(|| Self {
            source,
            changed,
            turns: config.review.agentic_max_hops,
            security: config.review.security_agentic,
            room: config.llm.max_context_tokens.saturating_mul(4),
            tree: OnceCell::new(),
            files: Mutex::default(),
        })
    }

    /// Empty if the files cannot be listed. They can still be read by name.
    async fn tree(&self) -> &BTreeSet<String> {
        let list = async || match &self.source {
            Source::Branch(branch) => branch.files.keys().cloned().collect(),
            Source::Github(target) => {
                // GitHub also accepts the commit here.
                let at = Snapshot {
                    commit: target.sha.into(),
                    tree: target.sha.into(),
                };
                let found = target.github.files(&target.pr.repo, &at, target.token);
                found.await.unwrap_or_else(|reason| {
                    eprintln!(
                        "Mira cannot search {}#{}: {reason}",
                        target.pr.repo, target.pr.number
                    );
                    BTreeSet::new()
                })
            }
        };
        self.tree.get_or_init(list).await
    }

    async fn read(&self, path: &str) -> Content {
        if let Some(known) = self.files.lock().unwrap().get(path) {
            return known.clone();
        }
        let content = match &self.source {
            Source::Branch(branch) => branch.read(path).await,
            Source::Github(target) => target.file(path).await.ok(),
        };
        let content: Content = content.map(|text| clean(&text).into());
        let mut files = self.files.lock().unwrap();
        files.insert(path.to_owned(), content.clone());
        content
    }

    /// The answer for the model, which also explains what went wrong.
    pub async fn run(&self, name: &str, args: &Value) -> String {
        match name {
            "read_file" => {
                let Some(path) = args["path"].as_str().filter(|s| !s.is_empty()) else {
                    return "[error: missing `path` argument]".into();
                };
                let tree = self.tree().await;
                if !tree.is_empty() && !tree.contains(path) {
                    return missing(path, tree);
                }
                match self.read(path).await {
                    Some(content) => window(path, &content, args),
                    None => format!("[failed to read `{path}`]"),
                }
            }
            "grep_repo" => {
                let search = match Search::new(args) {
                    Ok(search) => search,
                    Err(answer) => return answer,
                };
                let tree = self.tree().await;
                if tree.is_empty() {
                    return "[grep unavailable: repo tree not loaded]".into();
                }
                if search.names {
                    return search.paths(tree);
                }
                let selected = search.select(tree, &self.changed);
                let mut contents = vec![];
                for paths in selected.paths.chunks(READS) {
                    contents.extend(join_all(paths.iter().map(|path| self.read(path))).await);
                }
                let files = selected.paths.iter().zip(&contents);
                let files = files.map(|(path, content)| (path.as_str(), content.as_deref()));
                search.lines(files, selected.left_out)
            }
            _ => format!("[error: unknown tool `{name}`]"),
        }
    }
}
