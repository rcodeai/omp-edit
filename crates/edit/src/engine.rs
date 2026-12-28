//! Mode-neutral engine contract.
//!
//! Every edit mode (`replace`, `patch`, `apply_patch`, `hashline`, `sloppy`)
//! implements [`ModeEngine`]: a pure, in-memory transformation from a parsed
//! argument snapshot plus target file contents into staged file states.
//! Nothing here touches the filesystem for writes; the [`crate::session`]
//! drives previews, staging, and the host writer callback.

use std::path::PathBuf;

use crate::{
	error::EditError, files::FileSource, path_policy::PathPolicy, store::EditStore,
	stream_json::ArgSnapshot,
};

/// The edit variants the tool exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditMode {
	Replace,
	Patch,
	ApplyPatch,
	Hashline,
	Sloppy,
}

impl EditMode {
	/// Wire/settings name (`replace`, `patch`, `apply_patch`, `hashline`,
	/// `sloppy`).
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Replace => "replace",
			Self::Patch => "patch",
			Self::ApplyPatch => "apply_patch",
			Self::Hashline => "hashline",
			Self::Sloppy => "sloppy",
		}
	}

	/// Parse a wire/settings name.
	pub fn parse(name: &str) -> Option<Self> {
		Some(match name {
			"replace" => Self::Replace,
			"patch" => Self::Patch,
			"apply_patch" => Self::ApplyPatch,
			"hashline" => Self::Hashline,
			"sloppy" => Self::Sloppy,
			_ => return None,
		})
	}
}

/// What a staged file does to the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOp {
	Create,
	Update,
	Delete,
	/// Parsed and applied cleanly but produced no change; nothing is written.
	Noop,
}

impl FileOp {
	/// Wire label (`create` / `update` / `delete`); `Noop` reports as `update`
	/// like the TypeScript result shape did.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Create => "create",
			Self::Update | Self::Noop => "update",
			Self::Delete => "delete",
		}
	}
}

/// A resolved filesystem or host-owned opaque location.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Location {
	/// A filesystem path.
	Disk(PathBuf),
	/// Host-owned identity, never interpreted as a filesystem path.
	Virtual(String),
}

impl Location {
	/// The location as UTF-8, if it can be represented without loss.
	pub fn as_text(&self) -> Option<&str> {
		match self {
			Self::Disk(path) => path.to_str(),
			Self::Virtual(key) => Some(key),
		}
	}

	/// The location text for diagnostics.
	pub fn display(&self) -> std::borrow::Cow<'_, str> {
		match self {
			Self::Disk(path) => path.to_string_lossy(),
			Self::Virtual(key) => std::borrow::Cow::Borrowed(key),
		}
	}

	/// The location at the host writer boundary.
	pub(crate) fn writer_path(&self) -> PathBuf {
		match self {
			Self::Disk(path) => path.clone(),
			Self::Virtual(key) => PathBuf::from(key),
		}
	}

	/// Canonicalize the underlying filesystem path.
	pub fn canonical_key(&self) -> Self {
		match self {
			Self::Disk(path) => Self::Disk(crate::path_policy::canonical_key(path)),
			Self::Virtual(key) => Self::Virtual(key.clone()),
		}
	}

	pub(crate) fn capacity(&self) -> usize {
		match self {
			Self::Disk(path) => path.capacity(),
			Self::Virtual(key) => key.capacity(),
		}
	}

	/// Whether this is a disk notebook.
	pub fn is_notebook(&self) -> bool {
		matches!(self, Self::Disk(path) if crate::notebook::is_notebook_path(path))
	}
}

impl From<PathBuf> for Location {
	fn from(path: PathBuf) -> Self {
		Self::Disk(path)
	}
}

/// A resolved location plus the model-authored display path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
	pub location: Location,
	pub display:  String,
}

/// How the model-facing result header for a file is produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeaderKind {
	/// `[<display>]`.
	#[default]
	Path,
	/// `[<display>#TAG]` where TAG hashes the text that actually landed on
	/// disk (hashline).
	HashlineTag,
}

/// One file's fully computed post-edit state, ready to be written.
#[derive(Debug, Clone)]
pub struct StagedFile {
	/// Display path as authored (after suffix / tag recovery).
	pub display:            String,
	/// Resolved target location.
	pub location:           Location,
	pub op:                 FileOp,
	/// Destination for a rename (`*** Move to:` / hashline `MV`). The write
	/// request becomes a `move`; the result reports `Moved to <display>`.
	pub move_to:            Option<Resolved>,
	/// Whether the target existed before the edit.
	pub existed:            bool,
	/// Raw pre-edit bytes as text (BOM and line endings intact; notebook
	/// JSON). `None` for creates.
	pub before_raw:         Option<String>,
	/// LF-normalized, BOM-stripped pre-edit text (editable notebook text).
	pub before:             String,
	/// LF-normalized post-edit text. Equals `before` for `Noop`/`Delete`.
	pub after:              String,
	/// Bytes to persist: BOM + original line endings restored; notebook JSON
	/// serialized. `None` for `Delete`/`Noop`.
	pub persisted:          Option<String>,
	/// Diff reported in structured details (numbered `generate_diff_string`
	/// format for most modes; plain unified diff for `patch`/`apply_patch`).
	pub diff:               String,
	/// Numbered diff the model-facing compact preview is built from when it
	/// differs from `diff` (`patch`/`apply_patch`). `None` uses `diff`.
	pub preview_diff:       Option<String>,
	pub first_changed_line: Option<u32>,
	pub header:             HeaderKind,
	/// Lines rendered between the header and the preview (hashline block
	/// resolutions).
	pub before_preview:     Vec<String>,
	/// Lines rendered after the preview (sloppy recovery notes).
	pub after_preview:      Vec<String>,
	/// Rendered under a trailing `Warnings:` block.
	pub warnings:           Vec<String>,
	/// Replaces the whole rendered text (hashline no-op diagnostic).
	pub text_override:      Option<String>,
	/// Record a fresh snapshot of the written text in the store after the
	/// write lands (hashline) and warn when the persisted text drifted.
	pub record_snapshot:    bool,
	/// Clipboard state to publish once this file's write lands (hashline
	/// `CUT`/`PUT` registers).
	pub clipboard_after:    Option<crate::store::Clipboard>,
	/// The operations of this file the engine rejected while others applied
	/// (sloppy), as told to the model.
	pub rejection:          Option<String>,
}

impl StagedFile {
	/// Minimal staged update; callers fill in the optional fields.
	pub fn new(display: impl Into<String>, location: impl Into<Location>, op: FileOp) -> Self {
		Self {
			display: display.into(),
			location: location.into(),
			op,
			move_to: None,
			existed: true,
			before_raw: None,
			before: String::new(),
			after: String::new(),
			persisted: None,
			diff: String::new(),
			preview_diff: None,
			first_changed_line: None,
			header: HeaderKind::Path,
			before_preview: Vec::new(),
			after_preview: Vec::new(),
			warnings: Vec::new(),
			text_override: None,
			record_snapshot: false,
			clipboard_after: None,
			rejection: None,
		}
	}
}

/// One file's streamed diff preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviewFile {
	/// Display path as authored (after recovery when the engine resolved it).
	pub display:            String,
	pub diff:               Option<String>,
	pub first_changed_line: Option<u32>,
	/// Model-facing error text; mutually exclusive with `diff`.
	pub error:              Option<String>,
	pub op:                 Option<FileOp>,
	pub rename:             Option<String>,
}

/// Static projection of a payload (no filesystem access): target paths, the
/// per-file added-lines digest for stream matchers, and delete/move intents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inspection {
	/// Every path the payload targets, one entry per section (duplicates kept).
	pub paths:    Vec<String>,
	/// `(path, digest)` — the digest is the text the edit introduces into that
	/// file (added lines only, no patch grammar). Same-path sections merge.
	pub entries:  Vec<(String, String)>,
	/// Delete / move intents for the ACP permission gate.
	pub file_ops: Vec<FileOpIntent>,
}

/// A destructive file operation a payload declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpIntent {
	Delete { path: String },
	Move { from: String, to: String },
}

/// One independently authorized and staged operation in request order.
pub struct EditUnit<'a> {
	/// Authored source target, before host resolution.
	pub path: String,
	/// Authored destination of a move, when present.
	pub move_to: Option<String>,
	/// Every authored destination resolved during staging, in request order.
	pub destinations: Vec<String>,
	stage: Box<dyn Fn(&mut dyn FileSource, &EditStore) -> Result<Vec<StagedFile>, EditError> + Send + Sync + 'a>,
	settle: Option<Box<dyn Fn(&[StagedFile]) + Send + Sync + 'a>>,
	unique_target: bool,
}

impl<'a> EditUnit<'a> {
	pub fn new(
		path: String,
		move_to: Option<String>,
		stage: impl Fn(&mut dyn FileSource, &EditStore) -> Result<Vec<StagedFile>, EditError> + Send + Sync + 'a,
	) -> Self {
		let destinations = move_to.iter().cloned().collect();
		Self { path, move_to, destinations, stage: Box::new(stage), settle: None, unique_target: false }
	}

	pub(crate) fn with_settlement(mut self, settle: impl Fn(&[StagedFile]) + Send + Sync + 'a) -> Self {
		self.settle = Some(Box::new(settle));
		self
	}

	pub(crate) fn with_unique_target(mut self) -> Self {
		self.unique_target = true;
		self
	}

	/// Whether the plan rejects another unit resolving to this same target.
	/// The caller must resolve the plan's marked targets before committing and
	/// reject duplicate identities among them.
	#[must_use]
	pub fn requires_unique_target(&self) -> bool {
		self.unique_target
	}

	/// Publish state from confirmed writes only, before staging dependent units.
	pub fn settle(&self, confirmed: &[StagedFile]) {
		if let Some(settle) = &self.settle {
			settle(confirmed);
		}
	}

	/// Stage against the host's current view after preceding units settle.
	pub fn stage(
		&self,
		files: &mut dyn FileSource,
		store: &EditStore,
	) -> Result<Vec<StagedFile>, EditError> {
		(self.stage)(files, store)
	}
}

/// A mode engine: pure functions over an argument snapshot.
pub trait ModeEngine: Send + Sync {
	fn mode(&self) -> EditMode;

	/// Plan independently staged operations without accessing file contents.
	fn plan<'a>(
		&'a self,
		args: &ArgSnapshot,
		_policy: &PathPolicy,
	) -> Result<Vec<EditUnit<'a>>, EditError> {
		let inspection = self.inspect(args);
		let path = inspection.paths.first().cloned().unwrap_or_default();
		let move_to = inspection.file_ops.iter().rev().find_map(|op| match op {
			FileOpIntent::Move { to, .. } => Some(to.clone()),
			FileOpIntent::Delete { .. } => None,
		});
		let destinations = if self.mode() == EditMode::Patch {
			args.edits.iter().filter_map(|entry| entry.rename.clone()).collect()
		} else {
			move_to.iter().cloned().collect()
		};
		let args = args.clone();
		let mut unit = EditUnit::new(path, move_to, move |files, store| {
			self.stage(&args, files, store)
		});
		unit.destinations = destinations;
		Ok(vec![unit])
	}

	/// Per-file diff previews for a (possibly partial) payload. `streaming`
	/// is true while arguments are still arriving; engines trim the trailing
	/// partial section/line and never fail the whole preview on the trailing
	/// section's transient error.
	fn preview(
		&self,
		args: &ArgSnapshot,
		streaming: bool,
		files: &mut dyn FileSource,
		store: &EditStore,
	) -> Vec<PreviewFile>;

	/// Full parse + locate + apply in memory. A failure stages nothing,
	/// except that `sloppy` rejects failing operations alone: it stages the
	/// rest and reports the rejected ones in the file's text, failing only
	/// when no file changes. Multi-file payloads return one entry per file in
	/// payload order.
	fn stage(
		&self,
		args: &ArgSnapshot,
		files: &mut dyn FileSource,
		store: &EditStore,
	) -> Result<Vec<StagedFile>, EditError>;

	/// Static projection of the payload (no file reads).
	fn inspect(&self, args: &ArgSnapshot) -> Inspection;
}

#[cfg(test)]
mod location_tests {
	use super::Location;

	#[test]
	fn virtual_identity_is_not_path_normalized() {
		let location = Location::Virtual("provider:12/dir//../%2F?x#y".into());
		assert_eq!(location.canonical_key(), location);
		assert_ne!(location, Location::Virtual("provider:13/dir//../%2F?x#y".into()));
	}
}

#[cfg(test)]
mod planning_tests {
	use crate::{EditMode, PathPolicy, stream_json::{ArgSnapshot, EditEntry}};

	#[test]
	fn patch_plan_exposes_every_destination_and_final_move() {
		let policy = PathPolicy {
			cwd: ".".into(),
			home_dir: ".".into(),
			url_schemes: vec![],
			url_alias_schemes: vec![],
			plan_writable_roots: vec![],
			plan_active: false,
			block_auto_generated: false,
		};
		let args = ArgSnapshot {
			path: Some("vault://source".into()),
			edits: vec![
				EditEntry { op: Some("update".into()), rename: Some("vault://first//x".into()), ..EditEntry::default() },
				EditEntry { op: Some("update".into()), rename: Some("vault://last/../x".into()), ..EditEntry::default() },
			],
			has_edits: true,
			complete: true,
			..ArgSnapshot::default()
		};
		let engine = crate::modes::engine_for(EditMode::Patch, false, 0.0, false, 100);
		let units = engine.plan(&args, &policy).unwrap();
		assert_eq!(units[0].destinations, ["vault://first//x", "vault://last/../x"]);
		assert_eq!(units[0].move_to.as_deref(), Some("vault://last/../x"));
	}
}
