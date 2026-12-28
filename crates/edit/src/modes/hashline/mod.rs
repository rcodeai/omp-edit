//! `hashline` mode: `[path#TAG]` sections of line-anchored ops.
//! Port of the `@oh-my-pi/hashline` engine package plus the coding-agent
//! runner (`edit/hashline/*`).

pub mod apply;
pub mod block;
pub mod clipboard;
pub mod format;
pub mod input;
pub mod messages;
pub mod mismatch;
pub mod parser;
pub mod patcher;
pub mod prefixes;
pub mod preview;
pub mod recovery;
pub mod syntax;
pub mod tokenizer;
pub mod types;

use std::sync::{Arc, Mutex};

use self::{
	format::is_snapshot_tag,
	input::{Patch, SplitOptions},
	types::FileOp,
};
use crate::{
	engine::{EditMode, EditUnit, FileOpIntent, Inspection, ModeEngine, PreviewFile, StagedFile},
	error::EditError,
	files::FileSource,
	path_policy::PathPolicy,
	scan,
	store::EditStore,
	stream_json::ArgSnapshot,
};

pub struct HashlineEngine {
	pub enforce_seen_lines: bool,
	/// See [`crate::session::SessionConfig::max_columns`].
	pub max_columns:        usize,
}

impl ModeEngine for HashlineEngine {
	fn mode(&self) -> EditMode {
		EditMode::Hashline
	}

	fn plan<'a>(
		&'a self,
		args: &ArgSnapshot,
		_policy: &PathPolicy,
	) -> Result<Vec<EditUnit<'a>>, EditError> {
		let input = args.input.as_deref().unwrap_or_default();
		let patch = Patch::parse(input, &SplitOptions { cwd: None, path: None })?;
		if patch.sections.is_empty() {
			return Err(EditError::parse("No hashline sections found in input."));
		}
		let input: Arc<str> = Arc::from(input);
		let clipboard = Arc::new(Mutex::new(None));
		Ok(patch.sections.into_iter().map(|section| {
			let path = section.path.clone();
			let move_to = match section.file_op() {
				Ok(Some(FileOp::Move { dest })) => Some(dest.clone()),
				_ => None,
			};
			let patch = Mutex::new(Patch { sections: vec![section] });
			let input = Arc::clone(&input);
			let staging_clipboard = Arc::clone(&clipboard);
			let settled_clipboard = Arc::clone(&clipboard);
			EditUnit::new(path, move_to, move |files, store| {
				let current = staging_clipboard.lock().unwrap().clone()
					.unwrap_or_else(|| store.start_clipboard_batch());
				patcher::stage_patch_with_clipboard(
					&patch.lock().unwrap(), &input, self.enforce_seen_lines, self.max_columns, files, store, current,
				)
			}).with_settlement(move |confirmed| {
				if let Some(next) = confirmed.iter().rev().find_map(|file| file.clipboard_after.as_ref()) {
					*settled_clipboard.lock().unwrap() = Some(next.clone());
				}
			})
		}).collect())
	}

	fn preview(
		&self,
		args: &ArgSnapshot,
		streaming: bool,
		files: &mut dyn FileSource,
		store: &EditStore,
	) -> Vec<PreviewFile> {
		let Some(input) = args.input.as_deref().filter(|input| !input.is_empty()) else {
			return Vec::new();
		};
		match Patch::parse(input, &SplitOptions { cwd: Some(&files.policy().cwd), path: None }) {
			Ok(patch) if !patch.sections.is_empty() => {
				preview::preview_patch(&patch, streaming, files, store)
			},
			Ok(_) => Vec::new(),
			Err(_) if streaming => Vec::new(),
			Err(error) => {
				vec![PreviewFile { error: Some(error.to_string()), ..PreviewFile::default() }]
			},
		}
	}

	fn stage(
		&self,
		args: &ArgSnapshot,
		files: &mut dyn FileSource,
		store: &EditStore,
	) -> Result<Vec<StagedFile>, EditError> {
		let input = args.input.as_deref().unwrap_or_default();
		let patch =
			Patch::parse(input, &SplitOptions { cwd: Some(&files.policy().cwd), path: None })?;
		if patch.sections.is_empty() {
			let path = input::first_header_path(input, &SplitOptions {
				cwd:  Some(&files.policy().cwd),
				path: None,
			});
			return Err(match path {
				Some(path) => patcher::header_only_error(&path, files),
				None => EditError::parse("No hashline sections found in input."),
			});
		}
		patcher::stage_patch(&patch, input, self.enforce_seen_lines, self.max_columns, files, store)
	}

	fn inspect(&self, args: &ArgSnapshot) -> Inspection {
		inspect_input(args.input.as_deref().unwrap_or_default())
	}
}

/// Strip an `apply_patch` label such as `*** Update File:` from a path.
fn strip_path_noise(value: &str) -> String {
	let value = value.trim_start();
	let path = value.strip_prefix("***").and_then(|rest| {
		let rest = rest.trim_start();
		let (action, target) = match rest.as_bytes().first()?.to_ascii_lowercase() {
			b'a' => ("add", "file"),
			b'u' => ("update", "file"),
			b'd' => ("delete", "file"),
			b'm' => ("move", "to"),
			_ => return None,
		};
		let rest = scan::keyword(rest, action)?;
		let rest = scan::keyword(scan::space(rest)?, target)?;
		rest.trim_start().strip_prefix(':')
	});
	let path = path.unwrap_or(value).trim_start();
	if super::uri_candidate(path) {
		path.to_owned()
	} else {
		path.trim_end().to_owned()
	}
}

/// Find bracketed path rows and their full spans in a patch preview.
fn header_parts(input: &str) -> Vec<(String, usize, usize)> {
	let mut headers = Vec::new();
	let mut search = input.strip_prefix('\u{feff}').unwrap_or(input);
	while !search.is_empty() {
		let row = search.trim_start();
		let (line, next) = row.split_once('\n').unwrap_or((row, ""));
		let Some((inner, _)) = line
			.strip_prefix('[')
			.and_then(|line| line.split_once(']'))
			.filter(|(inner, after)| {
				!inner.is_empty() && !inner.contains('\r') && after.trim_start().is_empty()
			})
		else {
			search = next;
			continue;
		};
		let start = input.len() - search.len();
		let tail = &row[line.len()..];
		let nonblank = tail.trim_start();
		let end = if nonblank.is_empty() {
			input.len()
		} else {
			// Trailing blank rows belong to the header only up to a row ending.
			let whitespace = &tail[..tail.len() - nonblank.len()];
			input.len() - tail.len() + whitespace.rfind('\n').expect("row break")
		};
		let inner = inner
			.rsplit_once('#')
			.filter(|(_, tag)| is_snapshot_tag(tag))
			.map_or(inner, |(path, _)| path);
		let path = strip_path_noise(inner);
		if !path.is_empty() {
			headers.push((path, start, end));
		}
		// After a blank row, the closing boundary can also start the next row.
		search = if end == input.len() || input.as_bytes()[end - 1] == b'\n' {
			&input[end..]
		} else {
			&input[end + 1..]
		};
	}
	headers
}

fn inspect_input(input: &str) -> Inspection {
	let headers = header_parts(input);
	let paths = headers.iter().map(|(path, ..)| path.clone()).collect();
	let mut entries = Vec::<(String, String)>::new();
	for (index, (path, _, body_start)) in headers.iter().enumerate() {
		let body_end = headers
			.get(index + 1)
			.map_or(input.len(), |(_, start, _)| *start);
		let digest = super::added_lines(input[*body_start..body_end].lines()).unwrap_or_default();
		if digest.is_empty() {
			continue;
		}
		if let Some((_, existing)) = entries.iter_mut().find(|(candidate, _)| candidate == path) {
			existing.push('\n');
			existing.push_str(&digest);
		} else {
			entries.push((path.clone(), digest));
		}
	}
	let mut file_ops = Vec::new();
	if let Ok(patch) = Patch::parse(input, &SplitOptions { cwd: None, path: None }) {
		for section in patch.sections {
			if let Ok(Some(op)) = section.file_op() {
				match op {
					FileOp::Rem => file_ops.push(FileOpIntent::Delete { path: section.path.clone() }),
					FileOp::Move { dest } => file_ops
						.push(FileOpIntent::Move { from: section.path.clone(), to: dest.clone() }),
				}
			}
		}
	}
	Inspection { paths, entries, file_ops }
}

#[cfg(test)]
mod tests {
	use super::{HashlineEngine, inspect_input};
	use crate::{ModeEngine, PathPolicy, stream_json::ArgSnapshot};

	#[test]
	fn inspect_extracts_paths_and_added_lines_from_partial_input() {
		let inspected =
			inspect_input("[*** Update File: src/a.ts#ABCD]\nPUT 1.=1:\n+new\n[src/b.ts]\nCUT 2.=2");
		assert_eq!(inspected.paths, ["src/a.ts", "src/b.ts"]);
		assert_eq!(inspected.entries, [("src/a.ts".into(), "new".into())]);
	}

	#[test]
	fn plan_preserves_opaque_uri_and_move_destination() {
		let engine = HashlineEngine { enforce_seen_lines: false, max_columns: 100 };
		let policy = PathPolicy {
			cwd: "/workspace".into(),
			home_dir: "/home".into(),
			url_schemes: vec![],
			url_alias_schemes: vec![],
			plan_writable_roots: vec![],
			plan_active: false,
			block_auto_generated: false,
		};
		let args = ArgSnapshot {
			input: Some("\u{feff}[vault://a//../%2F?x#part  #ABCD]\nMV vault://b//%23?z \n".into()),
			complete: true,
			..ArgSnapshot::default()
		};
		let units = engine.plan(&args, &policy).unwrap();
		assert_eq!(units[0].path, "vault://a//../%2F?x#part  ");
		assert_eq!(units[0].move_to.as_deref(), Some("vault://b//%23?z "));
	}

	#[test]
	fn plan_keeps_absolute_paths_authored_even_under_root() {
		let engine = HashlineEngine { enforce_seen_lines: false, max_columns: 100 };
		let policy = PathPolicy {
			cwd: "/".into(), home_dir: "/".into(), url_schemes: vec![],
			url_alias_schemes: vec![], plan_writable_roots: vec![],
			plan_active: false, block_auto_generated: false,
		};
		let args = ArgSnapshot {
			input: Some("[/tmp/target#ABCD]\nREM\n[vault://other#ABCD]\nREM\n".into()),
			complete: true,
			..ArgSnapshot::default()
		};
		let units = engine.plan(&args, &policy).unwrap();
		assert_eq!(units[0].path, "/tmp/target");
		assert_eq!(units[1].path, "vault://other");
	}

	#[test]
	fn drive_targets_keep_disk_whitespace_rules() {
		let engine = HashlineEngine { enforce_seen_lines: false, max_columns: 100 };
		let policy = PathPolicy {
			cwd: "/".into(), home_dir: "/".into(), url_schemes: vec![],
			url_alias_schemes: vec![], plan_writable_roots: vec![],
			plan_active: false, block_auto_generated: false,
		};
		let args = ArgSnapshot {
			input: Some("[C://source  #ABCD]\nMV C://target  \n".into()),
			complete: true,
			..ArgSnapshot::default()
		};
		let units = engine.plan(&args, &policy).unwrap();
		assert_eq!(units[0].path, "C://source");
		assert_eq!(units[0].move_to.as_deref(), Some("C://target"));
	}

	#[test]
	fn clipboard_moves_between_confirmed_units_only() {
		use crate::{Location, files::FileCache, store::EditStore};

		let root = tempfile::tempdir().unwrap();
		std::fs::write(root.path().join("a"), "one\ntwo\n").unwrap();
		std::fs::write(root.path().join("b"), "other\n").unwrap();
		let policy = PathPolicy {
			cwd: root.path().to_owned(),
			home_dir: root.path().to_owned(),
			url_schemes: vec![],
			url_alias_schemes: vec![],
			plan_writable_roots: vec![],
			plan_active: false,
			block_auto_generated: false,
		};
		let store = EditStore::new();
		let a = store.record(&Location::Disk(std::fs::canonicalize(root.path().join("a")).unwrap()), "one\ntwo\n", None);
		let b = store.record(&Location::Disk(std::fs::canonicalize(root.path().join("b")).unwrap()), "other\n", None);
		let args = ArgSnapshot {
			input: Some(format!("[a#{a}]\nCUT 1\n[b#{b}]\nPUT >$\n")),
			complete: true,
			..ArgSnapshot::default()
		};
		let engine = HashlineEngine { enforce_seen_lines: false, max_columns: 100 };
		let units = engine.plan(&args, &policy).unwrap();
		let mut files = FileCache::new(policy);
		let cut = units[0].stage(&mut files, &store).unwrap();
		assert!(units[1].stage(&mut files, &store).is_err());
		units[0].settle(&cut);
		let pasted = units[1].stage(&mut files, &store).unwrap();
		assert_eq!(pasted[0].after, "other\none\n");
	}
}
