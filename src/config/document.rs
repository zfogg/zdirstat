use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
};

use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

use super::{Config, Error, KeyPath, Scope, file::ConfigFile};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Origin {
    Default,
    Personal,
    File(Scope, PathBuf),
    Environment,
    EnvironmentVar(&'static str),
    Dotenv(PathBuf),
    DotenvVar(PathBuf, &'static str),
    CommandLine,
    Merged,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("built-in default"),
            Self::Personal => f.write_str("verified personal profile"),
            Self::File(scope, path) => write!(f, "{} config {}", scope.name(), path.display()),
            Self::Environment => f.write_str("process environment ZDIRSTAT_VIM_KEYS"),
            Self::EnvironmentVar(name) => write!(f, "process environment {name}"),
            Self::Dotenv(path) => write!(f, "dotenv {} (ZDIRSTAT_VIM_KEYS)", path.display()),
            Self::DotenvVar(path, name) => write!(f, "dotenv {} ({name})", path.display()),
            Self::CommandLine => f.write_str("command line --vim-bindings"),
            Self::Merged => f.write_str("merged config layers"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueKind {
    String,
    Integer,
    Float,
    Boolean,
    OffsetDateTime,
    LocalDateTime,
    LocalDate,
    LocalTime,
    Array,
    Table,
}

impl ValueKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::Boolean => "boolean",
            Self::OffsetDateTime => "offset-date-time",
            Self::LocalDateTime => "local-date-time",
            Self::LocalDate => "local-date",
            Self::LocalTime => "local-time",
            Self::Array => "array",
            Self::Table => "table",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Located {
    pub value: Value,
    pub origin: Origin,
}

impl Located {
    pub fn kind(&self) -> ValueKind {
        match &self.value {
            Value::String(_) => ValueKind::String,
            Value::Integer(_) => ValueKind::Integer,
            Value::Float(_) => ValueKind::Float,
            Value::Boolean(_) => ValueKind::Boolean,
            Value::Datetime(date) => {
                let date = date.value();
                match (
                    date.date.is_some(),
                    date.time.is_some(),
                    date.offset.is_some(),
                ) {
                    (_, _, true) => ValueKind::OffsetDateTime,
                    (true, true, false) => ValueKind::LocalDateTime,
                    (true, false, false) => ValueKind::LocalDate,
                    _ => ValueKind::LocalTime,
                }
            }
            Value::Array(_) => ValueKind::Array,
            Value::InlineTable(_) => ValueKind::Table,
        }
    }

    pub fn toml(&self) -> String {
        self.value.to_string()
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub key: KeyPath,
    pub local: Option<Located>,
    pub saved: Option<Located>,
    pub effective: Option<Located>,
    pub default: Option<Located>,
    pub shadowed: Option<Located>,
}

#[derive(Clone, Debug)]
pub enum Change {
    CreateFile,
    Create(KeyPath, Value),
    Edit(KeyPath, Value),
    Delete(KeyPath),
    DeleteFile,
}

impl Change {
    pub const fn action(&self) -> &'static str {
        match self {
            Self::CreateFile => "create file",
            Self::Create(..) => "create",
            Self::Edit(..) => "edit",
            Self::Delete(..) => "delete",
            Self::DeleteFile => "delete file",
        }
    }

    pub fn key(&self) -> Option<&KeyPath> {
        match self {
            Self::Create(key, _) | Self::Edit(key, _) | Self::Delete(key) => Some(key),
            _ => None,
        }
    }

    fn canonical(self) -> Self {
        match self {
            Self::Create(key, value) => Self::Create(key.canonical(), value),
            Self::Edit(key, value) => Self::Edit(key.canonical(), value),
            Self::Delete(key) => Self::Delete(key.canonical()),
            _ => self,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Review {
    pub change: Change,
    pub before: Option<Located>,
    pub after: Option<Located>,
}

#[derive(Clone, Debug)]
pub struct Draft {
    config: Config,
    selected: usize,
    layers: Vec<(Scope, ConfigFile)>,
    document: DocumentMut,
    changes: Vec<Review>,
}

impl Draft {
    pub(super) fn new(config: Config, scope: Scope) -> Result<Self, Error> {
        let layers = config.layers(Some(&scope))?;
        let selected = layers
            .iter()
            .position(|(candidate, _)| candidate == &scope)
            .expect("selected scope included");
        let document = layers[selected].1.document.clone();
        Ok(Self {
            config,
            selected,
            layers,
            document,
            changes: Vec::new(),
        })
    }

    pub fn scope(&self) -> &Scope {
        &self.layers[self.selected].0
    }

    fn file(&self) -> &ConfigFile {
        &self.layers[self.selected].1
    }

    pub fn path(&self) -> &Path {
        &self.file().path
    }

    pub fn destination(&self) -> &Path {
        if self.deletes_file() {
            self.path()
        } else {
            &self.file().destination
        }
    }

    pub fn exists(&self) -> bool {
        self.file().original.is_some()
    }

    pub fn changes(&self) -> &[Review] {
        &self.changes
    }

    pub fn dirty(&self) -> bool {
        !self.changes.is_empty()
    }

    pub fn discard(&mut self) {
        self.document = self.file().document.clone();
        self.changes.clear();
    }

    pub fn get(&self, key: &KeyPath) -> Result<Option<Entry>, Error> {
        let entry = self.entry(key.clone().canonical(), &self.resolved()?);
        Ok(
            (entry.local.is_some() || entry.effective.is_some() || entry.shadowed.is_some())
                .then_some(entry),
        )
    }

    pub fn list(&self) -> Result<Vec<Entry>, Error> {
        let resolved = self.resolved()?;
        let keys = resolved
            .effective
            .keys()
            .chain(resolved.stored.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        Ok(keys
            .into_iter()
            .map(|key| self.entry(key, &resolved))
            .collect())
    }

    pub fn stage(&mut self, change: Change) -> Result<(), Error> {
        crate::operation_metrics::measured("config.stage", || self.apply(change.canonical(), false))
    }

    /// Review pending changes against a fresh snapshot of the chosen destination.
    /// The caller keeps its original draft until it commits the returned review.
    pub fn retarget(&self, scope: Scope) -> Result<Self, Error> {
        let mut draft = self.config.open(scope)?;
        for row in &self.changes {
            if draft.exists() && matches!(row.change, Change::CreateFile) {
                if self.changes.len() == 1 {
                    return Err(Error::message(format!(
                        "Config already exists at {}",
                        draft.path().display()
                    )));
                }
                continue;
            }
            draft.apply(row.change.clone(), true)?;
        }
        Ok(draft)
    }

    pub fn save(&mut self) -> Result<(), Error> {
        crate::operation_metrics::measured("config.save", || self.save_impl())
    }

    fn save_impl(&mut self) -> Result<(), Error> {
        if !self.dirty() {
            return Ok(());
        }
        let delete = self.deletes_file();
        let file = &mut self.layers[self.selected].1;
        let removing_destination = delete && file.path == file.destination;
        if delete {
            file.delete()?;
            file.original = None;
            file.document = DocumentMut::new();
            file.destination.clone_from(&file.path);
        } else {
            file.replace(self.document.clone())?;
        }
        let updated = file.clone();
        // Two scope names may select the same file (including existing links).
        for (index, (_, layer)) in self.layers.iter_mut().enumerate() {
            if index == self.selected {
                continue;
            }
            if layer.path == updated.path
                || ((!delete || removing_destination) && layer.destination == updated.destination)
            {
                layer.original.clone_from(&updated.original);
                layer.document.clone_from(&updated.document);
            }
        }
        self.changes.clear();
        Ok(())
    }

    pub fn vim_bindings(&self) -> Result<bool, Error> {
        let file_value = self
            .layers
            .iter()
            .rev()
            .find_map(|(_, file)| vim_value(&file.document));
        Ok(self.config.resolve_vim(file_value)?.0)
    }

    fn deletes_file(&self) -> bool {
        self.changes
            .iter()
            .any(|row| matches!(row.change, Change::DeleteFile))
    }

    fn apply(&mut self, change: Change, retarget: bool) -> Result<(), Error> {
        if self.deletes_file() {
            return Err(Error::message(
                "Finish or cancel the pending file removal first",
            ));
        }
        let mut next = self.document.clone();
        let local_origin = Origin::File(self.scope().clone(), self.destination().into());
        let before = change
            .key()
            .and_then(|key| lookup(&next, key))
            .map(|item| located(item, local_origin.clone()));
        match &change {
            Change::CreateFile if (self.exists() || self.dirty()) && !retarget => {
                return Err(Error::message(format!(
                    "Config already exists at {}",
                    self.path().display()
                )));
            }
            Change::DeleteFile => {
                if self.dirty() || !self.exists() {
                    return Err(Error::message(format!(
                        "No saved config file can be removed at {}",
                        self.path().display()
                    )));
                }
                next = DocumentMut::new();
            }
            Change::Create(key, value) | Change::Edit(key, value) => {
                if !retarget && before.is_some() == matches!(change, Change::Create(..)) {
                    let issue = if before.is_some() {
                        "already has a local value; use edit"
                    } else {
                        "has no local value; use create to add an override"
                    };
                    return Err(Error::message(format!(
                        "{key} {issue} in {}",
                        self.path().display()
                    )));
                }
                set(&mut next, key, value.clone())?;
            }
            Change::Delete(key) => {
                if before.is_none() && !retarget {
                    return Err(Error::message(format!(
                        "{key} has no local value in {}",
                        self.path().display()
                    )));
                }
                remove(&mut next, key);
            }
            Change::CreateFile => {}
        }
        validate(&next)
            .map_err(|error| Error::at("validate config draft", self.destination(), error))?;
        let after = change
            .key()
            .and_then(|key| lookup(&next, key))
            .map(|item| located(item, local_origin));
        self.document = next;
        self.changes.push(Review {
            change,
            before,
            after,
        });
        Ok(())
    }

    fn resolved(&self) -> Result<Resolved, Error> {
        let mut saved = Settings::new();
        let mut stored = Settings::new();
        for (index, (scope, file)) in self.layers.iter().enumerate() {
            let selected = self.file();
            let delete = self.deletes_file();
            if delete
                && (file.path == selected.path
                    || (selected.path == selected.destination && file.destination == selected.path))
            {
                continue;
            }
            // An arbitrary target also participates as the highest-priority layer.
            let doc = if index == self.selected
                || (!delete && file.destination == selected.destination)
            {
                &self.document
            } else {
                &file.document
            };
            let origin = Origin::File(scope.clone(), file.destination.clone());
            visit(doc.as_table(), &mut Vec::new(), &mut |key, item| {
                let value = located(item, origin.clone());
                stored.insert(key.clone(), value.clone());
                merge(&mut saved, key, value);
            });
        }
        let key = KeyPath::vim();
        let setting = saved.get(&key).and_then(|item| item.value.as_bool());
        let (value, origin) = self.config.resolve_vim(setting)?;
        let mut effective = saved.clone();
        if let Some(origin) = origin {
            merge(
                &mut effective,
                key,
                Located {
                    value: Value::from(value),
                    origin,
                },
            );
        }
        for (env_key, located) in self.config.setting_env_overlays()? {
            merge(&mut effective, env_key, located);
        }
        Ok(Resolved {
            saved,
            effective,
            stored,
        })
    }

    fn entry(&self, key: KeyPath, resolved: &Resolved) -> Entry {
        let local = lookup(&self.document, &key).map(|item| {
            located(
                item,
                Origin::File(self.scope().clone(), self.destination().into()),
            )
        });
        let default = if key == KeyPath::vim() {
            Some(Located {
                value: Value::from(false),
                origin: Origin::Default,
            })
        } else {
            super::settings::default_located(&key)
        };
        let effective = setting_at(&resolved.effective, &key).or_else(|| default.clone());
        let shadowed = effective
            .is_none()
            .then(|| resolved.stored.get(&key).cloned())
            .flatten();
        Entry {
            default,
            saved: setting_at(&resolved.saved, &key),
            effective,
            local,
            shadowed,
            key,
        }
    }
}

type Settings = BTreeMap<KeyPath, Located>;

struct Resolved {
    saved: Settings,
    effective: Settings,
    stored: Settings,
}

fn merge(dest: &mut Settings, key: KeyPath, incoming: Located) {
    let is_empty_table = incoming
        .value
        .as_inline_table()
        .is_some_and(InlineTable::is_empty);
    let subtree = dest
        .range(key.clone()..)
        .take_while(|(other, _)| other.0.starts_with(&key.0))
        .map(|(other, _)| other.clone())
        .collect::<Vec<_>>();
    if is_empty_table && subtree.iter().any(|other| other != &key) {
        return;
    }
    for child in subtree {
        dest.remove(&child);
    }
    for depth in 1..key.0.len() {
        dest.remove(&KeyPath(key.0[..depth].to_vec()));
    }
    dest.insert(key, incoming);
}

fn setting_at(settings: &Settings, key: &KeyPath) -> Option<Located> {
    if let Some(value) = settings.get(key) {
        return Some(value.clone());
    }
    let mut children = settings
        .range(key.clone()..)
        .take_while(|(other, _)| other.0.starts_with(&key.0))
        .peekable();
    let mut origin = children.peek()?.1.origin.clone();
    let mut table = InlineTable::new();
    for (path, item) in children {
        if origin != item.origin {
            origin = Origin::Merged;
        }
        set_value(&mut table, &path.0[key.0.len()..], item.value.clone())
            .expect("merged keys have no scalar ancestors");
    }
    Some(Located {
        value: Value::InlineTable(table),
        origin,
    })
}

fn located(item: &Item, origin: Origin) -> Located {
    let mut value = item
        .clone()
        .into_value()
        .expect("config contains TOML values");
    // A top-level comment belongs to the containing document, not the value.
    value.decor_mut().clear();
    Located { value, origin }
}

fn visit(table: &dyn TableLike, prefix: &mut Vec<String>, emit: &mut impl FnMut(KeyPath, &Item)) {
    for (key, item) in table.iter() {
        prefix.push(key.into());
        if let Some(nested) = item.as_table_like().filter(|nested| !nested.is_empty()) {
            visit(nested, prefix, emit);
        } else if !item.is_none() && !item.as_table().is_some_and(Table::is_implicit) {
            emit(KeyPath(prefix.clone()).canonical(), item);
        }
        prefix.pop();
    }
}

fn item_at<'a>(table: &'a dyn TableLike, path: &[String]) -> Option<&'a Item> {
    let (key, tail) = path.split_first()?;
    let item = table.get(key)?;
    if tail.is_empty() {
        Some(item)
    } else {
        item_at(item.as_table_like()?, tail)
    }
}

fn lookup<'a>(doc: &'a DocumentMut, key: &KeyPath) -> Option<&'a Item> {
    item_at(doc.as_table(), &key.0).or_else(|| {
        (key == &KeyPath::vim())
            .then(|| item_at(doc.as_table(), &KeyPath::vim_alias().0))
            .flatten()
    })
}

pub(super) fn validate(doc: &DocumentMut) -> Result<(), Error> {
    let check = |key: KeyPath| {
        item_at(doc.as_table(), &key.0)
            .map(|item| {
                item.as_bool()
                    .ok_or_else(|| Error::message(format!("{key} must be a TOML boolean")))
            })
            .transpose()
    };
    let canonical = check(KeyPath::vim())?;
    let alias = check(KeyPath::vim_alias())?;
    if matches!((canonical, alias), (Some(left), Some(right)) if left != right) {
        return Err(Error::message(
            "vimBindings conflicts with the tui.vim_keys alias in the same file",
        ));
    }
    super::settings::validate_document(doc)
}

pub(super) fn vim_value(doc: &DocumentMut) -> Option<bool> {
    lookup(doc, &KeyPath::vim()).and_then(Item::as_bool)
}

fn set(doc: &mut DocumentMut, key: &KeyPath, mut value: Value) -> Result<(), Error> {
    if let Some(previous) = lookup(doc, key).and_then(Item::as_value) {
        value.decor_mut().clone_from(previous.decor());
    }
    set_value(doc.as_table_mut(), &key.0, value)?;
    if key == &KeyPath::vim() {
        remove_at(doc.as_table_mut(), &KeyPath::vim_alias().0);
    }
    Ok(())
}

fn set_value(table: &mut dyn TableLike, path: &[String], value: Value) -> Result<(), Error> {
    let (head, tail) = path.split_first().expect("nonempty config path");
    if tail.is_empty() {
        if let Some(item) = table.get_mut(head) {
            *item = Item::Value(value);
        } else {
            table.insert(head, Item::Value(value));
        }
        return Ok(());
    }
    if !table.contains_key(head) {
        let mut child = Table::new();
        child.set_implicit(true);
        table.insert(head, Item::Table(child));
    }
    let child = table
        .get_mut(head)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| {
            Error::message(format!(
                "{} is already a value; edit that key to change its type",
                KeyPath(vec![head.clone()])
            ))
        })?;
    set_value(child, tail, value)
}

fn remove(doc: &mut DocumentMut, key: &KeyPath) {
    remove_at(doc.as_table_mut(), &key.0);
    if key == &KeyPath::vim() {
        remove_at(doc.as_table_mut(), &KeyPath::vim_alias().0);
    }
}

fn remove_at(table: &mut dyn TableLike, path: &[String]) {
    let (head, tail) = path.split_first().expect("nonempty config path");
    if tail.is_empty() {
        table.remove(head);
    } else if let Some(child) = table.get_mut(head).and_then(Item::as_table_like_mut) {
        remove_at(child, tail);
        if table
            .get(head)
            .and_then(Item::as_table)
            .is_some_and(|child| child.is_implicit() && child.is_empty())
        {
            table.remove(head);
        }
    }
}
