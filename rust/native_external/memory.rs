use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::JS_MAX_INTEGER;

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    legacy_dirs: Vec<PathBuf>,
}

impl Store {
    pub fn new(root: &Path, installed_entry: Option<PathBuf>) -> Self {
        let relative_package = "node_modules/@modelcontextprotocol/server-memory/dist";
        let legacy_dirs = installed_entry
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_owned)
            .into_iter()
            .chain(
                [
                    "memory-2.2.2-x64",
                    "memory-2.2.2-arm64",
                    "packages/memory-2.2.2",
                ]
                .into_iter()
                .map(|package| root.join(package).join(relative_package)),
            )
            .collect();
        Self {
            path: root.join("memory/graph.jsonl"),
            legacy_dirs,
        }
    }

    pub fn call(&self, tool: &str, args: JsonObject) -> Result<CallToolResult, ErrorData> {
        Ok(match tool {
            "create_entities" => {
                let args: Entities = super::args(args)?;
                self.run(true, |graph| Ok(graph.create_entities(args.entities)))
            }
            "create_relations" => {
                let args: Relations = super::args(args)?;
                self.run(true, |graph| graph.create_relations(args.relations))
            }
            "add_observations" => {
                let args: Observations = super::args(args)?;
                self.run(true, |graph| graph.add_observations(args.observations))
            }
            "delete_entities" => {
                let args: EntityNames = super::args(args)?;
                self.run(true, |graph| Ok(graph.delete_entities(&args.entity_names)))
            }
            "delete_observations" => {
                let args: Deletions = super::args(args)?;
                self.run(true, |graph| Ok(graph.delete_observations(args.deletions)))
            }
            "delete_relations" => {
                let args: Relations = super::args(args)?;
                self.run(true, |graph| Ok(graph.delete_relations(args.relations)))
            }
            "read_graph" => {
                let args: Read = super::args(args)?;
                if args.entity_types.as_ref().is_some_and(Vec::is_empty) {
                    return Err(ErrorData::invalid_params(
                        "entityTypes must contain a value",
                        None,
                    ));
                }
                let cap = bound(args.observation_limit, 0, "observationLimit")?;
                self.run(false, |graph| {
                    Ok(graph.view(
                        |entity| {
                            args.entity_types
                                .as_ref()
                                .is_none_or(|types| types.contains(&entity.entity_type))
                        },
                        usize::MAX,
                        cap,
                        args.entity_types.is_none(),
                    ))
                })
            }
            "search_nodes" => {
                let args: Search = super::args(args)?;
                if args.query.encode_utf16().count() > 2048 {
                    return Err(ErrorData::invalid_params(
                        "query must be at most 2048 characters",
                        None,
                    ));
                }
                let cap = bound(args.observation_limit, 0, "observationLimit")?;
                let limit = bound(args.limit, 1, "limit")?.unwrap_or(usize::MAX);
                let query = args.query.to_lowercase();
                self.run(false, |graph| {
                    Ok(graph.view(
                        |entity| {
                            entity.name.to_lowercase().contains(&query)
                                || entity.entity_type.to_lowercase().contains(&query)
                                || entity
                                    .observations
                                    .iter()
                                    .any(|value| value.to_lowercase().contains(&query))
                        },
                        limit,
                        cap,
                        false,
                    ))
                })
            }
            "open_nodes" => {
                let args: Open = super::args(args)?;
                let cap = bound(args.observation_limit, 0, "observationLimit")?;
                self.run(false, |graph| {
                    Ok(graph.view(
                        |entity| args.names.contains(&entity.name),
                        usize::MAX,
                        cap,
                        false,
                    ))
                })
            }
            _ => return Err(super::unknown_tool()),
        })
    }

    fn run(
        &self,
        write: bool,
        action: impl FnOnce(&mut Graph) -> Result<CallToolResult>,
    ) -> CallToolResult {
        let result = (|| {
            let dir = self
                .path
                .parent()
                .context("Missing memory store directory")?;
            fs::create_dir_all(dir)?;
            let _lock = store_lock(&self.path.with_extension("lock"))?;
            let mut graph = Graph::parse(self.read()?.as_deref().unwrap_or_default());
            let reply = action(&mut graph)?;
            if write {
                graph.save(&self.path)?;
            }
            Ok::<_, anyhow::Error>(reply)
        })();
        result.unwrap_or_else(|error| super::failure(format!("{error:#}")))
    }

    fn read(&self) -> Result<Option<String>> {
        let legacy = self
            .legacy_dirs
            .iter()
            .flat_map(|dir| [dir.join("memory.jsonl"), dir.join("memory.json")]);
        for path in std::iter::once(self.path.clone()).chain(legacy) {
            match fs::read_to_string(&path) {
                Ok(data) => return Ok(Some(data)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).context("Reading the memory graph"),
            }
        }
        Ok(None)
    }
}

fn store_lock(path: &Path) -> Result<File> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path)
        {
            Ok(lock) => return Ok(lock),
            Err(error) if error.raw_os_error() == Some(32) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error).context("Opening the memory graph lock"),
        }
    }
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Entity {
    name: String,
    entity_type: String,
    observations: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone, Hash, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Relation {
    from: String,
    to: String,
    relation_type: String,
}

#[derive(Deserialize, Serialize)]
struct Record<T> {
    #[serde(flatten)]
    value: T,
    #[serde(flatten)]
    fields: JsonObject,
}

impl<T> Record<T> {
    fn new(value: T, kind: &str) -> Self {
        Self {
            value,
            fields: JsonObject::from_iter([("type".to_owned(), json!(kind))]),
        }
    }
}

#[derive(Default)]
struct Graph {
    entities: Vec<Record<Entity>>,
    relations: Vec<Record<Relation>>,
    unreadable: Vec<String>,
}

impl Graph {
    fn parse(data: &str) -> Self {
        let mut graph = Self::default();
        for line in data.lines().filter(|line| !line.trim().is_empty()) {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                match value.get("type").and_then(Value::as_str) {
                    Some("entity") => {
                        if let Ok(record) = serde_json::from_value(value) {
                            graph.entities.push(record);
                            continue;
                        }
                    }
                    Some("relation") => {
                        if let Ok(record) = serde_json::from_value(value) {
                            graph.relations.push(record);
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            graph.unreadable.push(line.to_owned());
        }
        graph
    }

    fn save(&self, path: &Path) -> Result<()> {
        let mut staging =
            tempfile::NamedTempFile::new_in(path.parent().context("Missing memory directory")?)?;
        for entity in &self.entities {
            serde_json::to_writer(&mut staging, entity)?;
            writeln!(staging)?;
        }
        for relation in &self.relations {
            serde_json::to_writer(&mut staging, relation)?;
            writeln!(staging)?;
        }
        for line in &self.unreadable {
            writeln!(staging, "{line}")?;
        }
        staging.as_file().sync_all()?;
        staging.persist(path).context("Saving the memory graph")?;
        Ok(())
    }

    fn create_entities(&mut self, requested: Vec<Entity>) -> CallToolResult {
        let mut known: HashSet<_> = self
            .entities
            .iter()
            .map(|record| record.value.name.clone())
            .collect();
        let mut created = Vec::new();
        let mut skipped = Vec::new();
        for entity in requested {
            if known.insert(entity.name.clone()) {
                self.entities.push(Record::new(entity.clone(), "entity"));
                created.push(entity);
            } else {
                skipped.push(entity.name);
            }
        }
        let mut response = if skipped.is_empty() {
            result(json!({"entities":created}), json!(created))
        } else {
            result(
                json!({"entities":created,"skipped":skipped}),
                json!(created),
            )
        };
        if !skipped.is_empty() {
            response.content.push(ContentBlock::text(format!(
                "Skipped existing entities: {}. Use add_observations to append to them.",
                skipped.join(", ")
            )));
        }
        response
    }

    fn create_relations(&mut self, requested: Vec<Relation>) -> Result<CallToolResult> {
        let entities: HashSet<_> = self
            .entities
            .iter()
            .map(|record| record.value.name.as_str())
            .collect();
        for relation in &requested {
            for name in [&relation.from, &relation.to] {
                ensure!(
                    entities.contains(name.as_str()),
                    "Entity with name {name} not found"
                );
            }
        }
        let mut known: HashSet<_> = self
            .relations
            .iter()
            .map(|record| record.value.clone())
            .collect();
        let created: Vec<_> = requested
            .into_iter()
            .filter(|relation| known.insert(relation.clone()))
            .collect();
        self.relations.extend(
            created
                .iter()
                .cloned()
                .map(|relation| Record::new(relation, "relation")),
        );
        Ok(result(json!({"relations":created}), json!(created)))
    }

    fn add_observations(&mut self, requested: Vec<Append>) -> Result<CallToolResult> {
        let mut results = Vec::new();
        for item in requested {
            let record = self
                .entities
                .iter_mut()
                .find(|record| record.value.name == item.entity_name)
                .with_context(|| format!("Entity with name {} not found", item.entity_name))?;
            let mut known: HashSet<_> = record.value.observations.iter().cloned().collect();
            let added: Vec<_> = item
                .contents
                .into_iter()
                .filter(|value| known.insert(value.clone()))
                .collect();
            record.value.observations.extend(added.iter().cloned());
            results.push(json!({"entityName":item.entity_name,"addedObservations":added}));
        }
        Ok(result(json!({"results":results}), json!(results)))
    }

    fn delete_entities(&mut self, names: &[String]) -> CallToolResult {
        let present: HashSet<_> = self
            .entities
            .iter()
            .map(|record| record.value.name.as_str())
            .collect();
        let missing: Vec<_> = names
            .iter()
            .filter(|name| !present.contains(name.as_str()))
            .map(String::as_str)
            .collect();
        self.entities
            .retain(|record| !names.contains(&record.value.name));
        self.relations.retain(|record| {
            !names.contains(&record.value.from) && !names.contains(&record.value.to)
        });
        let removed = names.len() - missing.len();
        deleted(format!(
            "Deleted {removed} entities. Missing entities: {}.",
            missing.len()
        ))
    }

    fn delete_observations(&mut self, requested: Vec<Deletion>) -> CallToolResult {
        let mut count = 0;
        let mut missing = Vec::new();
        for item in requested {
            if let Some(record) = self
                .entities
                .iter_mut()
                .find(|record| record.value.name == item.entity_name)
            {
                let old = record.value.observations.len();
                record
                    .value
                    .observations
                    .retain(|value| !item.observations.contains(value));
                count += old - record.value.observations.len();
            } else {
                missing.push(item.entity_name);
            }
        }
        let suffix = if missing.is_empty() {
            String::new()
        } else {
            format!(" Missing entities: {}.", missing.join(", "))
        };
        deleted(format!("Deleted {count} observations.{suffix}"))
    }

    fn delete_relations(&mut self, requested: Vec<Relation>) -> CallToolResult {
        let old = self.relations.len();
        let requested: HashSet<_> = requested.into_iter().collect();
        self.relations
            .retain(|record| !requested.contains(&record.value));
        deleted(format!("Deleted {} relations.", old - self.relations.len()))
    }

    fn view(
        &self,
        filter: impl Fn(&Entity) -> bool,
        limit: usize,
        observation_cap: Option<usize>,
        all_relations: bool,
    ) -> CallToolResult {
        let matches: Vec<_> = self
            .entities
            .iter()
            .map(|item| &item.value)
            .filter(|entity| filter(entity))
            .take(limit)
            .collect();
        let names: HashSet<_> = matches.iter().map(|entity| entity.name.as_str()).collect();
        let entities: Vec<_> = matches
            .into_iter()
            .map(|entity| match observation_cap {
                Some(cap) => json!({"name":entity.name,"entityType":entity.entity_type,
                "observations":&entity.observations[..cap.min(entity.observations.len())],
                "observationCount":entity.observations.len()}),
                None => json!(entity),
            })
            .collect();
        let relations: Vec<_> = self
            .relations
            .iter()
            .map(|item| &item.value)
            .filter(|relation| {
                all_relations
                    || names.contains(relation.from.as_str())
                    || names.contains(relation.to.as_str())
            })
            .collect();
        CallToolResult::structured(json!({"entities":entities,"relations":relations}))
    }
}

fn result(structured: Value, text: Value) -> CallToolResult {
    let mut reply = CallToolResult::structured(structured);
    reply.content = vec![ContentBlock::text(text.to_string())];
    reply
}

fn deleted(message: String) -> CallToolResult {
    let mut reply = CallToolResult::structured(json!({"success":true,"message":message}));
    reply.content = vec![ContentBlock::text(message)];
    reply
}

fn bound(value: Option<u64>, min: u64, name: &str) -> Result<Option<usize>, ErrorData> {
    value
        .map(|value| {
            if (min..=JS_MAX_INTEGER).contains(&value) {
                Ok(usize::try_from(value).unwrap_or(usize::MAX))
            } else {
                Err(ErrorData::invalid_params(format!("Invalid {name}"), None))
            }
        })
        .transpose()
}

#[derive(Deserialize)]
struct Entities {
    entities: Vec<Entity>,
}
#[derive(Deserialize)]
struct Relations {
    relations: Vec<Relation>,
}
#[derive(Deserialize)]
struct Observations {
    observations: Vec<Append>,
}
#[derive(Deserialize)]
struct Deletions {
    deletions: Vec<Deletion>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntityNames {
    entity_names: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Append {
    entity_name: String,
    contents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Deletion {
    entity_name: String,
    observations: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Read {
    entity_types: Option<Vec<String>>,
    observation_limit: Option<u64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Search {
    query: String,
    limit: Option<u64>,
    observation_limit: Option<u64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Open {
    names: Vec<String>,
    observation_limit: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(store: &Store, tool: &str, args: Value) -> CallToolResult {
        store.call(tool, args.as_object().unwrap().clone()).unwrap()
    }

    fn data(store: &Store, tool: &str, args: Value) -> Value {
        let reply = run(store, tool, args);
        assert_ne!(reply.is_error, Some(true), "{reply:?}");
        reply.structured_content.unwrap()
    }

    #[test]
    fn preserves_legacy_records_and_verifies_all_graph_operations() -> Result<()> {
        let root = tempfile::tempdir()?;
        let old = root.path().join(
            "memory-2.2.2-x64/node_modules/@modelcontextprotocol/server-memory/dist/memory.jsonl",
        );
        fs::create_dir_all(old.parent().unwrap())?;
        let original = concat!(
            "{\"type\":\"entity\",\"name\":\"Hà Nội\",\"entityType\":\"City\",\"observations\":[\"Vietnam\"],\"createdAt\":\"original\"}\n",
            "{\"type\":\"futureRecord\",\"value\":9}\n",
            "malformed line\n",
        );
        fs::write(&old, original)?;
        let store = Store::new(root.path(), None);
        assert_eq!(
            data(&store, "read_graph", json!({}))["entities"][0]["name"],
            "Hà Nội"
        );
        assert!(!store.path.exists());

        let entities = data(
            &store,
            "create_entities",
            json!({"entities":[
                {"name":"Huế","entityType":"City","observations":[]},
                {"name":"Huế","entityType":"Other","observations":["discard"]},
                {"name":"Hà Nội","entityType":"Other","observations":["discard"]}
            ]}),
        );
        assert_eq!(entities["entities"].as_array().unwrap().len(), 1);
        assert_eq!(entities["skipped"], json!(["Huế", "Hà Nội"]));

        let edge = json!({"from":"Hà Nội","to":"Huế","relationType":"connectedTo"});
        let invalid = json!({"from":"Hà Nội","to":"missing","relationType":"connectedTo"});
        assert_eq!(
            run(
                &store,
                "create_relations",
                json!({"relations":[edge, invalid]})
            )
            .is_error,
            Some(true)
        );
        assert_eq!(
            data(&store, "read_graph", json!({}))["relations"],
            json!([])
        );
        assert_eq!(
            data(&store, "create_relations", json!({"relations":[edge,edge]}))["relations"],
            json!([edge])
        );

        assert_eq!(
            run(
                &store,
                "add_observations",
                json!({"observations":[
                    {"entityName":"Hà Nội","contents":["unchanged"]},
                    {"entityName":"missing","contents":["bad"]}
                ]})
            )
            .is_error,
            Some(true)
        );
        assert_eq!(
            data(
                &store,
                "add_observations",
                json!({"observations":[
                    {"entityName":"Hà Nội","contents":["Vietnam","Capital","Capital"]}
                ]})
            )["results"][0]["addedObservations"],
            json!(["Capital"])
        );

        let reopened = Store::new(root.path(), None);
        let search = data(
            &reopened,
            "search_nodes",
            json!({"query":"CAPITAL","limit":1,"observationLimit":1}),
        );
        assert_eq!(search["entities"][0]["observations"], json!(["Vietnam"]));
        assert_eq!(search["entities"][0]["observationCount"], 2);
        assert_eq!(search["relations"], json!([edge]));
        assert_eq!(
            data(&reopened, "open_nodes", json!({"names":["Huế"]}))["relations"],
            json!([edge])
        );
        assert_eq!(
            data(&reopened, "read_graph", json!({"entityTypes":["Other"]}))["entities"],
            json!([])
        );

        assert_eq!(
            data(
                &reopened,
                "delete_observations",
                json!({"deletions":[
                    {"entityName":"Hà Nội","observations":["Capital"]}
                ]})
            )["success"],
            true
        );
        assert_eq!(
            data(&reopened, "delete_relations", json!({"relations":[edge]}))["success"],
            true
        );
        assert_eq!(
            data(&reopened, "read_graph", json!({}))["relations"],
            json!([])
        );
        data(&reopened, "create_relations", json!({"relations":[edge]}));
        assert_eq!(
            data(&reopened, "delete_entities", json!({"entityNames":["Huế"]}))["success"],
            true
        );
        let final_graph = data(&reopened, "read_graph", json!({}));
        assert_eq!(
            final_graph["entities"],
            json!([{"name":"Hà Nội","entityType":"City","observations":["Vietnam"]}])
        );
        assert_eq!(final_graph["relations"], json!([]));
        assert_eq!(fs::read_to_string(old)?, original);
        let on_disk = fs::read_to_string(&store.path)?;
        assert!(on_disk.contains("\"createdAt\":\"original\""));
        assert!(on_disk.contains("{\"type\":\"futureRecord\",\"value\":9}\nmalformed line\n"));
        assert!(
            store
                .call(
                    "search_nodes",
                    json!({"query":"x","limit":0}).as_object().unwrap().clone()
                )
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_writers_keep_every_entity() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut calls = Vec::new();
        for index in 0..12 {
            let store = Store::new(root.path(), None);
            calls.push(tokio::task::spawn_blocking(move || {
                data(
                    &store,
                    "create_entities",
                    json!({"entities":[{
                        "name":format!("test-{index}"),"entityType":"Test","observations":[]
                    }]}),
                )
            }));
        }
        for call in calls {
            call.await?;
        }
        let graph = data(&Store::new(root.path(), None), "read_graph", json!({}));
        assert_eq!(graph["entities"].as_array().unwrap().len(), 12);
        Ok(())
    }
}
