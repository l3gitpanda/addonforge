//! AddonForge core: Tauri commands the UI calls over IPC.

mod backup;
mod catalog;
mod fingerprint;
mod icons;
mod install;
mod net;
pub mod log;
mod recycle;
mod secrets;
mod selfupdate;
mod signing;
mod sources;
mod state;
mod wow;

use catalog::{Catalog, CatalogEntry, Stats};
use serde::{Deserialize, Serialize};
use sources::{normalize_version, Remote, ResolveOpts, Source};
use state::{AppState, Installed};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::State;
use tokio::sync::{Mutex, Semaphore};
use wow::{AddonFolder, WowInstall};

pub const USER_AGENT: &str = concat!(
    "AddonForge/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/l3gitpanda/addonforge)"
);
pub const REPO_URL: &str = "https://github.com/l3gitpanda/addonforge";

struct App {
    /// Every request goes through this gate (see `net.rs`).
    net: net::Net,
    state: Mutex<AppState>,
    catalog: Mutex<Option<(Catalog, &'static str)>>,
    stats: Mutex<Option<Stats>>,
    /// icon key -> data URL, for this run (disk cache underneath).
    icon_cache: Mutex<HashMap<String, Option<String>>>,
    /// The OS credential store, or why it could not be opened.
    secrets: Result<Arc<secrets::Secrets>, String>,
}

type Shared = Arc<App>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// ---------------------------------------------------------------- packages

#[derive(Serialize, Clone, Debug)]
pub struct MissingDep {
    pub folder: String,
    pub catalog_id: Option<String>,
    pub name: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Package {
    pub key: String,
    pub name: String,
    pub folders: Vec<String>,
    pub installed_version: Option<String>,
    /// A manually installed Questie and QuestieDB pair in GitHub bundle format.
    #[serde(skip)]
    installed_bundle_version: Option<String>,
    /// The exact CurseForge file this folder's fingerprint matched, when known.
    #[serde(skip)]
    installed_curse_file: Option<String>,
    pub author: Option<String>,
    pub notes: Option<String>,
    pub source: Option<Source>,
    pub source_label: String,
    pub source_url: Option<String>,
    pub curse_id: Option<u64>,
    pub catalog_id: Option<String>,
    /// Catalogue `notice` for this addon, shown on its row.
    pub notice: Option<String>,
    pub supports_forever: bool,
    /// Highest Forever-range `## Interface:` number in any of its folders (the
    /// patch-day check compares it with the client's own number).
    pub forever_interface: Option<u32>,
    /// True when AddonForge installed this itself (exact version known).
    pub managed: bool,
    /// Installed from a zip on disk: the zip's file name. Such a package has no
    /// `source` and is never updated by the app.
    pub from_zip: Option<String>,
    pub pinned: bool,
    pub ignored: bool,
    pub missing_deps: Vec<MissingDep>,
    /// `## IconTexture` of the first folder that has one (resolved lazily by `package_icons`).
    pub icon_texture: Option<String>,
    pub remote_version: Option<String>,
    pub remote_forever: Option<bool>,
    pub remote_prerelease: bool,
    pub update_available: bool,
    /// ok | update | curse-update | unknown | curse-only | no-source | no-key | error | checking
    pub status: String,
    pub note: String,
    /// Helper scripts the last install left out (only set on install results).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// Set when the addon's files are plainly for another edition of the game
    /// ("Retail 12.0.7"), e.g. a Retail Leatrix in a Forever folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wrong_edition: Option<String>,
}

/// Flag installed addons whose TOCs only name another edition of the game. On
/// Forever, Classic Era numbers are NOT flagged: the game offers to load those as
/// out of date, and many still work. Only Retail and the other Classic editions
/// (a different game entirely) are, because they install fine and then fail.
fn mark_wrong_edition(pkgs: &mut [Package], folders: &[AddonFolder], flavor: &str, client: Option<u32>) {
    let by_name: HashMap<String, &AddonFolder> = folders.iter().map(|f| (f.folder.to_ascii_lowercase(), f)).collect();
    for p in pkgs.iter_mut() {
        let fs: Vec<&AddonFolder> = p.folders.iter().filter_map(|n| by_name.get(&n.to_ascii_lowercase()).copied()).collect();
        let verdicts: Vec<Option<bool>> = fs.iter().map(|f| wow::fits_game(f, flavor, client)).collect();
        if verdicts.contains(&Some(true)) || !verdicts.contains(&Some(false)) {
            continue;
        }
        let nums: Vec<u32> = fs.iter().flat_map(|f| f.interfaces.iter().copied()).collect();
        if flavor == "forever" && nums.iter().any(|n| (10000..20000).contains(n)) {
            continue;
        }
        let mut labels: Vec<String> = Vec::new();
        for n in nums {
            let label = format!("{} {}", wow::edition_name(n), wow::interface_version(n));
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        labels.truncate(3);
        if !labels.is_empty() {
            p.wrong_edition = Some(labels.join(", "));
        }
    }
}

fn addons_dir(install: &str) -> PathBuf {
    Path::new(install).join("Interface").join("AddOns")
}

/// Where release zips wait between download and install, outside the AddOns folder.
fn downloads_dir() -> PathBuf {
    AppState::dir().join("downloads")
}

fn pick_source(
    entry: Option<&CatalogEntry>,
    f: &AddonFolder,
    managed: Option<&Installed>,
) -> Option<Source> {
    // What we installed it from wins: it's what the user chose. Wago is the
    // exception since build 25: its updater keys went Patreon-only, so a
    // package once installed from Wago falls through to any other source.
    if let Some(m) = managed {
        // A zip from disk has nowhere to update from, whatever its TOC names.
        if m.source == LOCAL_SOURCE {
            return None;
        }
        if let Some(s) = Source::from_parts(&m.source, &m.source_id) {
            // The author moved the repo: follow the catalogue's current name, so
            // whoever registers the old name cannot ship updates to this install.
            let mut retired = false;
            if let (Source::Github(saved), Some(e)) = (&s, entry) {
                if let Some(current) = &e.github {
                    if e.github_moved_from.iter().any(|old| old.eq_ignore_ascii_case(saved)) {
                        return Some(Source::Github(current.clone()));
                    }
                }
                // The repo was deleted: use whatever else the entry offers.
                retired = e.github_gone.iter().any(|gone| gone.eq_ignore_ascii_case(saved));
            }
            if !retired && !matches!(s, Source::Wago(_)) {
                return Some(s);
            }
        }
    }
    if let Some(e) = entry {
        if let Some(r) = &e.github {
            return Some(Source::Github(r.clone()));
        }
        if sources::curseforge::available() && !e.curse_locked {
            if let Some(c) = e.curse {
                return Some(Source::Curse(c));
            }
        }
        if let Some(i) = e.wowi {
            return Some(Source::Wowi(i));
        }
        if let Some(t) = &e.tukui {
            return Some(Source::Tukui(t.clone()));
        }
    }
    if sources::curseforge::available() {
        if let Some(c) = f.curse {
            return Some(Source::Curse(c));
        }
    }
    if let Some(i) = f.wowi {
        return Some(Source::Wowi(i));
    }
    if let Some(site) = &f.website {
        if let Some(repo) = sources::parse_github_repo(site) {
            return Some(Source::Github(repo));
        }
    }
    None
}

/// An addon whose author has switched off downloads in other apps. CurseForge
/// gives no other app a download for it, whatever the key, so these say whose
/// choice it was and never suggest that a key would help. What the user can
/// do instead: download the zip in a browser and install it from disk.
const CURSE_AUTHOR_ONLY_UPDATE: &str =
    "Its author lets only CurseForge's own app download it, so AddonForge can't update it. The link opens its page: download the zip there, then use Install from zip";
const CURSE_AUTHOR_ONLY_INSTALL: &str =
    "Its author lets only CurseForge's own app download it, so AddonForge can't install it. Open its CurseForge page, download the zip there, then use Install from zip in My addons";

/// `Installed::source` of an addon installed from a zip on disk. Not a
/// `Source`: there is nothing to resolve it against, so it is never updated.
const LOCAL_SOURCE: &str = "local";
const LOCAL_LABEL: &str = "Zip file";

/// The note on a row installed from a zip on disk.
fn local_note(file: &str) -> String {
    let from = if file.is_empty() { "a zip file".to_string() } else { format!("a zip file ({file})") };
    format!("Installed from {from}. AddonForge doesn't update it: install a newer zip to replace it")
}

/// Why a row whose only home is CurseForge is link only. Without a key the
/// fix is the user's to make, so say so; when the author opted out, say that.
fn curse_only_note(author_opted_out: bool, have_key: bool) -> &'static str {
    if author_opted_out {
        CURSE_AUTHOR_ONLY_UPDATE
    } else if have_key {
        "Only on CurseForge: AddonForge can't update it, but the link works"
    } else {
        "On CurseForge: add your CurseForge API key in Settings and AddonForge can update it. The link works meanwhile"
    }
}

/// A failed resolve, in words for the user. CurseForge's opt-out comes back
/// as a tagged error; the tag is for the code, not for a toast.
fn resolve_error(e: &anyhow::Error) -> String {
    let msg = e.to_string();
    if msg.starts_with(sources::curseforge::OPT_OUT) {
        CURSE_AUTHOR_ONLY_INSTALL.into()
    } else {
        msg
    }
}

/// Why a CurseForge search row can't be installed here, for the row to show:
/// `None` when it can be.
fn curse_link_reason(pick: &sources::curseforge::Pick) -> Option<&'static str> {
    use sources::curseforge::Pick;
    match pick {
        Pick::Ready(_) | Pick::NeedsFile(_) => None,
        Pick::OptOut => Some("author"),
        Pick::NoForeverFile => Some("no-forever"),
    }
}

/// Group scanned folders into packages and attach sources.
fn build_packages(st: &AppState, cat: &Catalog, folders: &[AddonFolder]) -> Vec<Package> {
    let mut by_folder: HashMap<String, &CatalogEntry> = HashMap::new();
    let mut by_wago: HashMap<&str, &CatalogEntry> = HashMap::new();
    let mut by_curse: HashMap<u64, &CatalogEntry> = HashMap::new();
    let mut by_wowi: HashMap<u64, &CatalogEntry> = HashMap::new();
    for e in &cat.addons {
        for f in &e.folders {
            by_folder.insert(f.to_ascii_lowercase(), e);
        }
        if let Some(w) = &e.wago {
            by_wago.insert(w.as_str(), e);
        }
        if let Some(c) = e.curse {
            by_curse.insert(c, e);
        }
        if let Some(i) = e.wowi {
            by_wowi.insert(i, e);
        }
    }

    // Folders we installed ourselves are authoritative: they stay with their package.
    let mut managed_folder: HashMap<String, &str> = HashMap::new();
    for (key, rec) in &st.installed {
        for f in &rec.folders {
            managed_folder.insert(f.to_ascii_lowercase(), key.as_str());
        }
    }
    let on_disk: HashMap<String, &AddonFolder> =
        folders.iter().map(|f| (f.folder.to_ascii_lowercase(), f)).collect();
    // Issue #8: CurseForge publishes QuestieDB as its own project, ahead of the
    // GitHub bundle. A QuestieDB that came from CurseForge (and that we did not
    // install) is checked as itself, and Questie then updates from CurseForge
    // too, because the GitHub bundle would overwrite the separate QuestieDB.
    let questie_db_split = !managed_folder.contains_key("questiedb")
        && on_disk.get("questiedb").and_then(|f| f.curse).is_some_and(|id| {
            Some(id) != cat.addons.iter().find(|e| e.id == "questie").and_then(|e| e.curse)
        });

    // First pass: direct keys (managed / catalogue / ids / standalone).
    let direct_key = |f: &AddonFolder| -> (String, Option<&CatalogEntry>) {
        let folder_name = f.folder.to_ascii_lowercase();
        let managed_owner = managed_folder.get(&folder_name).copied();
        let questie_db = f.folder.eq_ignore_ascii_case("QuestieDB");
        let questie_owner = managed_folder.get("questie").copied().unwrap_or("cat:questie");
        let cat_entry = by_folder
            .get(&folder_name)
            .copied()
            // QuestieDB can be installed separately. Group only when Questie is present
            // and no other package owns the database folder.
            .filter(|e| e.id != "questie" || !questie_db || (
                !questie_db_split
                    && on_disk.contains_key("questie")
                    && managed_owner.unwrap_or(questie_owner) == questie_owner
            ))
            .or_else(|| f.wago.as_deref().and_then(|w| by_wago.get(w).copied()))
            .or_else(|| f.curse.and_then(|c| by_curse.get(&c).copied()))
            .or_else(|| f.wowi.and_then(|i| by_wowi.get(&i).copied()));
        if let Some(k) = managed_owner {
            let entry = k
                .strip_prefix("cat:")
                .and_then(|id| cat.addons.iter().find(|e| e.id == id))
                .or(cat_entry);
            return (k.to_string(), entry);
        }
        let key = if questie_db && cat_entry.is_some_and(|e| e.id == "questie") {
            questie_owner.to_string()
        } else if let Some(e) = cat_entry {
            format!("cat:{}", e.id)
        } else if let Some(w) = &f.wago {
            format!("wago:{w}")
        } else if let Some(i) = f.wowi {
            format!("wowi:{i}")
        } else if let Some(c) = f.curse {
            format!("curse:{c}")
        } else {
            format!("folder:{}", f.folder)
        };
        (key, cat_entry)
    };

    // Prefer an explicit parent, then a required dependency backed by Group
    // or a shared name stem (e.g. DBM-GUI -> DBM-Core).
    fn module_of<'a>(f: &AddonFolder, on_disk: &HashMap<String, &'a AddonFolder>) -> Option<&'a AddonFolder> {
        if let Some(p) = &f.part_of {
            if let Some(parent) = on_disk.get(&p.to_ascii_lowercase()) {
                return Some(parent);
            }
        }
        if let Some(group) = &f.group {
            if f.dependencies.iter().any(|d| d.eq_ignore_ascii_case(group)) {
                if let Some(parent) = on_disk.get(&group.to_ascii_lowercase()) {
                    if !parent.folder.eq_ignore_ascii_case(&f.folder) {
                        return Some(parent);
                    }
                }
            }
        }
        stem_parent(f, on_disk)
    }
    // A required dependency whose name stem matches (Details_Streamer -> Details).
    fn stem_parent<'a>(f: &AddonFolder, on_disk: &HashMap<String, &'a AddonFolder>) -> Option<&'a AddonFolder> {
        let stem = |s: &str| s.split(['_', '-']).next().unwrap_or(s).to_ascii_lowercase();
        let my_stem = stem(&f.folder);
        f.dependencies.iter().filter_map(|d| on_disk.get(&d.to_ascii_lowercase()).copied())
            .find(|parent| parent.folder != f.folder && stem(&parent.folder) == my_stem)
    }

    let mut keyed: Vec<(String, Option<&CatalogEntry>, &AddonFolder)> = Vec::with_capacity(folders.len());
    for f in folders {
        let (k, e) = direct_key(f);
        keyed.push((k, e, f));
    }
    let has_package_owner = |key: &str, folder: &AddonFolder| {
        !key.starts_with("folder:")
            || managed_folder.contains_key(&folder.folder.to_ascii_lowercase())
    };
    // Resolve existing module ownership before adopting required dependencies.
    let key_of: HashMap<String, (String, Option<&CatalogEntry>)> = keyed
        .iter()
        .map(|(k, e, f)| (f.folder.to_ascii_lowercase(), (k.clone(), *e)))
        .collect();
    // A Wago id alone no longer owns a folder named after its parent: Wago is
    // not a source, and authors tag plugins that ship inside the main zip
    // (Details_Streamer) with their own Wago ids. Such a folder joins Details.
    let wago_plugin = |key: &str, folder: &AddonFolder| {
        key.starts_with("wago:")
            && !managed_folder.contains_key(&folder.folder.to_ascii_lowercase())
            && stem_parent(folder, &on_disk).is_some()
    };
    for item in keyed.iter_mut() {
        if has_package_owner(&item.0, item.2) && !wago_plugin(&item.0, item.2) {
            continue;
        }
        let mut cur = item.2;
        for _ in 0..4 {
            let Some(parent) = module_of(cur, &on_disk) else { break };
            let Some((k, e)) = key_of.get(&parent.folder.to_ascii_lowercase()) else { break };
            item.0 = k.clone();
            item.1 = *e;
            // An identified package owns this module even if it
            // depends on another package in the same group.
            if has_package_owner(k, parent) {
                break;
            }
            cur = parent;
        }
    }

    // Adopt unowned dependency groups only after their module membership is known.
    let required_roots: Vec<_> = keyed.iter().filter_map(|(key, entry, f)| {
        let e = entry.filter(|e| e.group_required_dependencies)?;
        let primary = e.folders.first()?;
        primary.eq_ignore_ascii_case(&f.folder).then(|| (key.clone(), e, *f))
    }).collect();
    let mut adopted = HashMap::new();
    for (key, _, f) in &keyed {
        if has_package_owner(key, f) || key != &format!("folder:{}", f.folder)
            || f.folder.to_ascii_lowercase().starts_with("blizzard_")
        {
            continue;
        }
        let mut roots = required_roots.iter().filter(|(_, _, root)| {
            root.dependencies.iter().any(|name| name.eq_ignore_ascii_case(&f.folder))
        });
        let Some((owner, entry, _)) = roots.next() else { continue };
        if roots.next().is_none() {
            adopted.insert(key.clone(), (owner.clone(), *entry));
        }
    }
    for item in &mut keyed {
        if let Some((key, entry)) = adopted.get(&item.0) {
            item.0 = key.clone();
            item.1 = Some(*entry);
        }
    }

    // key -> (entry, folders)
    let mut groups: Vec<(String, Option<&CatalogEntry>, Vec<&AddonFolder>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (key, entry, f) in keyed {
        match index.get(&key) {
            Some(&i) => {
                groups[i].2.push(f);
                if groups[i].1.is_none() {
                    groups[i].1 = entry;
                }
            }
            None => {
                index.insert(key.clone(), groups.len());
                groups.push((key, entry, vec![f]));
            }
        }
    }

    let mut out = Vec::new();
    for (key, entry, fs) in groups {
        let in_group: Vec<String> = fs.iter().map(|f| f.folder.to_ascii_lowercase()).collect();
        let primary = entry
            .filter(|e| e.group_required_dependencies)
            .and_then(|e| e.folders.first())
            .and_then(|name| fs.iter().copied().find(|f| f.folder.eq_ignore_ascii_case(name)))
            .or_else(|| head_folder(&fs))
            .unwrap();
        let managed = st.installed.get(&key);
        let from_zip = managed.filter(|m| m.source == LOCAL_SOURCE).map(|m| m.source_id.clone());
        let name = entry
            .map(|e| e.name.clone())
            .unwrap_or_else(|| primary.title.clone());
        let installed_version = managed.map(|m| m.version.clone()).filter(|v| !v.is_empty())
            .or_else(|| entry.filter(|e| e.group_required_dependencies).and_then(|_| primary.version.clone()))
            .or_else(|| fs.iter().find_map(|f| f.version.clone()))
            .filter(|v| !v.is_empty() && !v.starts_with('@'));
        // A zip from disk never gains a source from its TOC or the catalogue:
        // the files are the user's choice, not something the app can update.
        let source = if from_zip.is_some() {
            None
        } else {
            let source = pick_source(entry, primary, managed)
                .or_else(|| fs.iter().find_map(|f| pick_source(None, f, None)));
            match entry {
                Some(e) if questie_db_split && e.id == "questie" && managed.is_none()
                    && !e.curse_locked && sources::curseforge::available() =>
                    e.curse.map(Source::Curse).or(source),
                _ => source,
            }
        };
        let installed_bundle_version = if managed.is_none()
            && primary.folder.eq_ignore_ascii_case("Questie")
            && matches!(&source, Some(Source::Github(repo)) if repo.eq_ignore_ascii_case("Questie/Questie"))
        {
            let database_version = fs.iter().find(|f| f.folder.eq_ignore_ascii_case("QuestieDB"))
                .and_then(|f| f.version.as_deref());
            primary.version.as_deref().zip(database_version).map(|(questie, database)| {
                format!("Questie-v{}+v{}", normalize_version(questie), normalize_version(database))
            })
        } else {
            None
        };
        let curse_id = entry.and_then(|e| e.curse).or_else(|| fs.iter().find_map(|f| f.curse));
        let supports_forever = fs.iter().any(|f| f.supports_forever());
        let forever_interface = fs
            .iter()
            .flat_map(|f| f.interfaces.iter().copied())
            .filter(|n| wow::FOREVER_INTERFACE_RANGE.contains(n))
            .max();

        // Required dependencies that are not on disk at all.
        let mut missing: Vec<MissingDep> = Vec::new();
        for f in &fs {
            for d in &f.dependencies {
                let dl = d.to_ascii_lowercase();
                if dl.starts_with("blizzard_") || on_disk.contains_key(&dl) || in_group.contains(&dl) {
                    continue;
                }
                if missing.iter().any(|m| m.folder.eq_ignore_ascii_case(d)) {
                    continue;
                }
                let ce = by_folder.get(&dl).copied();
                missing.push(MissingDep {
                    folder: d.clone(),
                    catalog_id: ce.map(|e| e.id.clone()),
                    name: ce.map(|e| e.name.clone()),
                });
            }
        }

        let mut notice = entry.and_then(|e| e.notice.clone()).filter(|n| !n.trim().is_empty());
        let (status, mut note) = match &source {
            _ if from_zip.is_some() => ("local".to_string(), local_note(from_zip.as_deref().unwrap_or_default())),
            Some(Source::Wago(_)) => (
                "no-source".to_string(),
                "Wago isn't a source any more (its updater keys are Patreon-only): reinstall from GitHub or CurseForge".to_string(),
            ),
            Some(_) => ("unknown".to_string(), String::new()),
            None if curse_id.is_some() => (
                "curse-only".to_string(),
                curse_only_note(entry.is_some_and(|e| e.curse_locked), sources::curseforge::available()).to_string(),
            ),
            None => ("no-source".to_string(), "No update source found in its files".to_string()),
        };
        // One line per CurseForge-only row: the catalogue's own wording replaces
        // the generic sentence rather than appearing underneath it.
        if status == "curse-only" {
            if let Some(n) = notice.take() {
                note = n;
            }
        }
        // Link-only rows must never send people to the project page's main
        // Download button, which serves the Retail build on multi-edition projects.
        let curse_link = (status == "curse-only")
            .then(|| curse_id.map(|c| sources::curseforge::link_for(c, entry.and_then(|e| e.url.as_deref()), st.allow_prerelease)))
            .flatten();
        if curse_link.as_ref().is_some_and(|l| !l.exact) {
            note = format!("{} {}", note.trim_end(), sources::curseforge::PICK_FOREVER);
        }
        let mut folder_names: Vec<String> = fs.iter().map(|f| f.folder.clone()).collect();
        folder_names.sort();
        out.push(Package {
            pinned: st.pinned.contains(&key),
            ignored: st.ignored.contains(&key),
            key,
            name,
            folders: folder_names,
            installed_version,
            installed_bundle_version,
            installed_curse_file: None,
            author: primary.author.clone(),
            notes: entry.map(|e| e.desc.clone()).filter(|d| !d.is_empty()).or_else(|| primary.notes.clone()),
            source_label: match (&from_zip, &source) {
                (Some(_), _) => LOCAL_LABEL.to_string(),
                (None, s) => s.as_ref().map(|s| s.label()).unwrap_or_default(),
            },
            source_url: curse_link
                .map(|l| l.url)
                .or_else(|| source.as_ref().map(|s| s.url()))
                .or_else(|| curse_id.map(|c| format!("https://www.curseforge.com/projects/{c}")))
                .or_else(|| entry.and_then(|e| e.url.clone())),
            source,
            curse_id,
            catalog_id: entry.map(|e| e.id.clone()),
            notice,
            supports_forever,
            forever_interface,
            managed: managed.is_some(),
            from_zip,
            missing_deps: missing,
            icon_texture: std::iter::once(primary)
                .chain(fs.iter().copied())
                .find_map(|f| f.icon_texture.clone()),
            remote_version: None,
            remote_forever: None,
            remote_prerelease: false,
            update_available: false,
            status,
            note,
            skipped: Vec::new(),
            wrong_edition: None,
        });
    }
    out.sort_by_key(|a| a.name.to_ascii_lowercase());
    out
}

/// The folder a group of folders is named after: one that needs no other
/// folder of the group (as a dependency or a parent), then the shortest name.
fn head_folder<'a>(fs: &[&'a AddonFolder]) -> Option<&'a AddonFolder> {
    let in_group: Vec<String> = fs.iter().map(|f| f.folder.to_ascii_lowercase()).collect();
    let is_root = |f: &AddonFolder| {
        !f.dependencies.iter().any(|d| in_group.contains(&d.to_ascii_lowercase()))
            && f.part_of.as_ref().map(|p| !in_group.contains(&p.to_ascii_lowercase())).unwrap_or(true)
    };
    fs.iter().copied().min_by_key(|f| (!is_root(f), f.folder.len(), f.folder.clone()))
}

async fn catalog_cached(app: &App) -> Catalog {
    let mut guard = app.catalog.lock().await;
    if guard.is_none() {
        let loaded = catalog::load(&app.net).await;
        logi!("catalogue loaded: {} entries ({})", loaded.0.addons.len(), loaded.1);
        *guard = Some(loaded);
    }
    guard.as_ref().unwrap().0.clone()
}

async fn stats_cached(app: &App) -> Stats {
    let mut guard = app.stats.lock().await;
    if guard.is_none() {
        let s = catalog::load_stats(&app.net).await;
        logi!("stats loaded: {} entries ({})", s.entries.len(), if s.updated.is_empty() { "none" } else { s.updated.as_str() });
        *guard = Some(s);
    }
    guard.as_ref().unwrap().clone()
}

/// Icon for one thing, via the run cache: `local:<install>|<texture>` or `url:<https>`.
async fn icon_cached(app: &App, cache_key: String, produce: impl std::future::Future<Output = Option<String>>) -> Option<String> {
    if let Some(v) = app.icon_cache.lock().await.get(&cache_key) {
        return v.clone();
    }
    let v = produce.await;
    app.icon_cache.lock().await.insert(cache_key, v.clone());
    v
}

fn entry_hint(cat: &Catalog, pkg: &Package) -> (Option<String>, Option<bool>) {
    let entry = pkg
        .catalog_id
        .as_ref()
        .and_then(|id| cat.addons.iter().find(|e| &e.id == id));
    (entry.and_then(|e| e.asset_hint.clone()), entry.and_then(|e| e.forever))
}

fn entry_offers(e: &CatalogEntry, src: &Source) -> bool {
    match src {
        Source::Github(repo) => e.github.as_deref().map(|g| g.eq_ignore_ascii_case(repo)).unwrap_or(false),
        Source::Wago(id) => e.wago.as_ref() == Some(id),
        Source::Wowi(id) => e.wowi == Some(*id),
        Source::Tukui(id) => e.tukui.as_ref() == Some(id),
        Source::Curse(id) => e.curse == Some(*id),
    }
}

fn entry_for_source<'a>(cat: &'a Catalog, key: &str, src: &Source) -> Option<&'a CatalogEntry> {
    key.strip_prefix("cat:").and_then(|id| cat.addons.iter().find(|e| e.id == id))
        .or_else(|| cat.addons.iter().find(|e| entry_offers(e, src)))
}

fn key_for_source(cat: &Catalog, st: &AppState, src: &Source, requested: Option<&str>) -> String {
    let entry = entry_for_source(cat, "", src);
    if let Some(key) = requested {
        // An imported list can't take a catalogue addon's identity for a source
        // that entry doesn't list.
        let claims_other_entry = key
            .strip_prefix("cat:")
            .and_then(|id| cat.addons.iter().find(|e| e.id == id))
            .is_some_and(|e| !entry_offers(e, src));
        if !claims_other_entry && (st.installed.contains_key(key) || entry.is_none()) {
            return key.to_string();
        }
    }
    let canonical = entry.map(|e| format!("cat:{}", e.id))
        .unwrap_or_else(|| format!("{}:{}", src.kind(), src.id()));
    if st.installed.contains_key(&canonical) {
        return canonical;
    }
    // Reuse an existing installation of this source.
    st.installed.iter().filter(|(_, rec)| {
        match (Source::from_parts(&rec.source, &rec.source_id), src) {
            (Some(Source::Github(a)), Source::Github(b)) => a.eq_ignore_ascii_case(b),
            (Some(a), b) => &a == b,
            _ => false,
        }
    }).map(|(key, _)| key).min().cloned().unwrap_or(canonical)
}

fn apply_remote(pkg: &mut Package, mut remote: Remote, vouched: Option<bool>) {
    if remote.forever == Some(false) && vouched == Some(true) {
        remote.forever = None;
    }
    let same = [
        pkg.installed_version.as_deref(),
        pkg.installed_bundle_version.as_deref(),
        pkg.installed_curse_file.as_deref(),
    ]
    .into_iter().flatten().any(|v| sources::same_version(v, &remote.version));
    pkg.update_available = !same;
    pkg.status = if same { "ok".into() } else { "update".into() };
    pkg.note = match remote.forever {
        Some(false) => "Latest release does not list a Forever build".into(),
        _ => String::new(),
    };
    pkg.remote_forever = remote.forever;
    pkg.remote_prerelease = remote.prerelease;
    pkg.remote_version = Some(remote.version);
}

fn protected_package_folders(st: &AppState, packages: &[Package], key: &str) -> HashMap<String, String> {
    let mut protected = HashMap::new();
    // Include recorded claims; the installer only enforces them for existing folders.
    for (owner, rec) in &st.installed {
        if owner != key {
            for folder in &rec.folders {
                protected.insert(folder.to_ascii_lowercase(), owner.clone());
            }
        }
    }
    for package in packages {
        if package.key != key {
            for folder in &package.folders {
                protected.insert(folder.to_ascii_lowercase(), package.key.clone());
            }
        }
    }
    protected
}

fn record_install(st: &mut AppState, key: &str, rec: &Installed) {
    let folders: HashSet<String> = rec.folders.iter().map(|f| f.to_ascii_lowercase()).collect();
    // Successful placement transfers any stale claims to the new owner.
    st.installed.retain(|owner, previous| {
        if owner == key || previous.folders.is_empty() {
            return true;
        }
        previous.folders.retain(|f| !folders.contains(&f.to_ascii_lowercase()));
        !previous.folders.is_empty()
    });
    st.installed.insert(key.to_string(), rec.clone());
}

async fn resolve_into(app: &App, pkg: &mut Package, cat: &Catalog) {
    let Some(src) = pkg.source.clone() else { return };
    let st = app.state.lock().await.clone();
    if matches!(src, Source::Wago(_)) {
        return;
    }
    let (hint, vouched) = entry_hint(cat, pkg);
    let opts = ResolveOpts {
        asset_hint: hint.as_deref(),
        prerelease: st.allow_prerelease,
    };
    match sources::resolve(&app.net, &src, opts).await {
        Ok(r) => apply_remote(pkg, r, vouched),
        Err(e) => {
            let msg = e.to_string();
            if msg.starts_with(sources::curseforge::OPT_OUT) {
                // Not an error: the author only publishes through CurseForge's own app.
                pkg.status = "curse-only".into();
                // One line only: the catalogue's wording wins when it has one.
                pkg.note = pkg.notice.take().unwrap_or_else(|| CURSE_AUTHOR_ONLY_UPDATE.to_string());
                return;
            }
            loge!("check {}: {e}", pkg.key);
            pkg.status = "error".into();
            pkg.note = msg;
        }
    }
}

/// The version numbers inside a release name: "Bartender4-4.16.0" -> [4, 16, 0].
/// Only a token that starts with a digit counts, so the "4" in the addon's own
/// name is not mistaken for a version.
fn version_numbers(s: &str) -> Option<Vec<u64>> {
    let token = s
        .split(|c: char| c.is_whitespace() || matches!(c, '-' | '_' | '/' | '(' | ')'))
        .filter_map(|t| {
            let t = t.trim().trim_end_matches(".zip").trim_start_matches(['v', 'V']);
            let digits_and_dots = !t.is_empty()
                && t.starts_with(|c: char| c.is_ascii_digit())
                && t.chars().all(|c| c.is_ascii_digit() || c == '.');
            digits_and_dots.then_some(t)
        })
        .next_back()?;
    let parts: Vec<u64> = token.split('.').filter(|p| !p.is_empty()).map(|p| p.parse().unwrap_or(0)).collect();
    (!parts.is_empty()).then_some(parts)
}

/// Is `remote` plainly a later version than `installed`? Anything we cannot
/// read as a version answers no: a wrong "update available" is worse than none.
fn later_version(installed: &str, remote: &str) -> bool {
    match (version_numbers(installed), version_numbers(remote)) {
        (Some(have), Some(there)) => {
            let len = have.len().max(there.len());
            let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
            (0..len).find_map(|i| match at(&there, i).cmp(&at(&have, i)) {
                std::cmp::Ordering::Equal => None,
                other => Some(other == std::cmp::Ordering::Greater),
            }).unwrap_or(false)
        }
        _ => false,
    }
}

/// A row we are not allowed to download still gets to say what the author
/// published. Reads the update-check batch that is already in memory: no extra
/// request, nothing written to disk, and never a download link.
fn curse_listing_into(pkg: &mut Package, prerelease: bool) {
    let Some(id) = pkg.curse_id.or(match &pkg.source {
        Some(Source::Curse(c)) => Some(*c),
        _ => None,
    }) else {
        return;
    };
    // The update check's batch is in the cache now: point the row at the exact
    // Forever file, or at the file list with a line saying which one to pick.
    let link = sources::curseforge::link_for(id, pkg.source_url.as_deref(), prerelease);
    let pick = sources::curseforge::PICK_FOREVER;
    let exact = link.exact;
    // A zip install's note is about the zip; the hint joins it only when an
    // update is reported below.
    let zip = pkg.from_zip.is_some();
    if link.exact && !zip {
        pkg.note = pkg.note.replace(pick, "").trim_end().to_string();
    } else if !link.exact && !zip && !pkg.note.contains(pick) {
        pkg.note = format!("{} {pick}", pkg.note.trim_end()).trim_start().to_string();
    }
    pkg.source_url = Some(link.url);
    let Some(listing) = sources::curseforge::cached_info(id)
        .and_then(|m| sources::curseforge::latest_listing(&m, prerelease))
    else {
        return;
    };
    let installed = pkg
        .installed_version
        .clone()
        .or_else(|| pkg.installed_bundle_version.clone());
    pkg.remote_version = Some(listing.version.clone());
    pkg.remote_prerelease = listing.prerelease;
    let same = installed
        .iter()
        .chain(pkg.installed_curse_file.iter())
        .any(|v| sources::same_version(v, &listing.version));
    if same {
        return;
    }
    match installed.as_deref() {
        Some(have) if later_version(have, &listing.version) => {
            pkg.status = "curse-update".into();
            pkg.note = if exact {
                format!("{} is on CurseForge; you have {have}. The CurseForge link downloads it; then use Install from zip.", listing.version)
            } else {
                format!("{} is on CurseForge; you have {have}. {pick} Then use Install from zip.", listing.version)
            };
        }
        // A zip's own note says where its files came from, which matters more
        // than a listing that is not newer.
        _ if pkg.from_zip.is_some() => {}
        Some(have) => pkg.note = format!("CurseForge lists {}; you have {have}.", listing.version),
        None => pkg.note = format!("CurseForge lists {}.", listing.version),
    }
}

async fn check_all(app: Shared, pkgs: &mut [Package], cat: &Catalog) {
    let mut curse_ids: Vec<u64> = pkgs
        .iter()
        .filter(|p| !p.ignored)
        .filter_map(|p| match &p.source {
            Some(Source::Curse(id)) => Some(*id),
            // Link-only rows join the same batch, so saying what the author
            // published costs no extra request.
            None => p.curse_id,
            _ => None,
        })
        .collect();
    curse_ids.sort_unstable();
    curse_ids.dedup();
    // Offline mode, or a source switched off: those rows say so and nothing is
    // asked. The gate would refuse the requests anyway; this keeps them out of
    // the activity list and gives each row a reason instead of an error.
    for p in pkgs.iter_mut().filter(|p| !p.ignored && p.status == "unknown") {
        if let Some(reason) = p.source.as_ref().and_then(|s| app.net.refusal(s.purpose())) {
            p.status = "unknown".into();
            p.note = reason.not_checked();
        }
    }
    let curse_refused = app.net.refusal(net::Purpose::CurseForge).is_some();
    if !curse_ids.is_empty() && sources::curseforge::available() && !curse_refused {
        match sources::curseforge::prefetch(&app.net, &curse_ids).await {
            Ok(n) => logi!("curseforge: prefetched {n} of {} addons in one request", curse_ids.len()),
            Err(e) => loge!("curseforge prefetch: {e}"),
        }
    }
    let sem = Arc::new(Semaphore::new(6));
    let mut set = tokio::task::JoinSet::new();
    for (i, p) in pkgs.iter().enumerate() {
        if p.source.is_none() || p.ignored || p.source.as_ref().is_some_and(|s| app.net.refusal(s.purpose()).is_some()) {
            continue;
        }
        let mut p = p.clone();
        let cat = cat.clone();
        let sem = sem.clone();
        let app_ref = app.clone();
        set.spawn(async move {
            let _permit = sem.acquire().await;
            resolve_into(&app_ref, &mut p, &cat).await;
            (i, p)
        });
    }
    while let Some(Ok((i, p))) = set.join_next().await {
        pkgs[i] = p;
    }
    let prerelease = app.state.lock().await.allow_prerelease;
    // Zip installs joined the batch too (no source, maybe a CurseForge id), so
    // a newer release of an opted-out addon is still reported.
    for p in pkgs.iter_mut().filter(|p| p.status == "curse-only" || p.status == "local") {
        curse_listing_into(p, prerelease);
    }
}

/// Where an update of `pkg` would come from. A zip from disk has none, and
/// says so in words rather than as a missing source.
fn update_source(pkg: &Package) -> Result<Source, String> {
    if pkg.from_zip.is_some() {
        return Err(format!(
            "{} was installed from a zip file, so AddonForge can't update it: download a newer zip and install it the same way",
            pkg.name
        ));
    }
    pkg.source.clone().ok_or_else(|| "This addon has no update source".to_string())
}

// ---------------------------------------------------------------- commands

#[derive(Serialize)]
struct Settings {
    version: String,
    build: u32,
    install_path: Option<String>,
    install: Option<WowInstall>,
    allow_prerelease: bool,
    ignored_count: usize,
    state_file: String,
    log_file: String,
    catalog_source: Option<String>,
    catalog_updated: Option<String>,
    catalog_count: usize,
    repo_url: String,
    /// `ADDONFORGE_TAB=browse|settings` opens on that tab (screenshots, testing).
    start_tab: Option<String>,
    /// ForeverSVFix is set up on this install (see `wow::svfix_present`).
    svfix: bool,
    /// There is a CurseForge API key to use (search + install from CurseForge).
    has_curse: bool,
    /// Whose key that is: "user" (their own), "embedded" (built in) or "none".
    curse_key: sources::curseforge::KeyOrigin,
    /// Where CurseForge hands out API keys.
    curse_key_page: String,
    /// What the OS credential store is called here; `None` when it could not be opened.
    secret_store: Option<String>,
    /// Install everything that has an update right after the launch check.
    auto_update: bool,
    /// This build can update itself (it has an update channel of its own).
    self_update: bool,
    /// What a reversible removal is called here: "Recycle Bin" or "Trash".
    recycle_label: String,
    /// Offline mode and the network switches.
    network: net::Policy,
    /// How often the automatic update check runs (hours; 0 = each launch).
    check_every_hours: u32,
    /// When an update check last ran, in seconds since 1970 (0 = never).
    last_update_check: u64,
    /// Back up WTF automatically before updating.
    backup_before_update: bool,
    /// The game client's version and interface number ("1.60.1", 16001), when
    /// the launcher's .build.info says.
    client_version: Option<String>,
    client_interface: Option<u32>,
}

#[tauri::command]
async fn get_settings(app: State<'_, Shared>) -> Result<Settings, String> {
    let st = app.state.lock().await.clone();
    let install = st.install_path.as_deref().and_then(|p| wow::describe_install(Path::new(p)));
    let client = st.install_path.as_deref().and_then(|p| wow::client_interface(Path::new(p)));
    let cat = app.catalog.lock().await.clone();
    Ok(Settings {
        version: selfupdate::version().into(),
        build: selfupdate::build(),
        install_path: st.install_path.clone(),
        install,
        allow_prerelease: st.allow_prerelease,
        ignored_count: st.ignored.len(),
        state_file: AppState::path().to_string_lossy().to_string(),
        log_file: log::path().to_string_lossy().to_string(),
        catalog_source: cat.as_ref().map(|c| c.1.to_string()),
        catalog_updated: cat.as_ref().map(|c| c.0.updated.clone()),
        catalog_count: cat.as_ref().map(|c| c.0.addons.len()).unwrap_or(0),
        repo_url: REPO_URL.into(),
        start_tab: std::env::var("ADDONFORGE_TAB").ok().filter(|t| !t.is_empty()),
        svfix: st.install_path.as_deref().map(|p| wow::svfix_present(Path::new(p))).unwrap_or(false),
        has_curse: sources::curseforge::available(),
        curse_key: sources::curseforge::key_origin(),
        curse_key_page: sources::curseforge::KEY_PAGE.into(),
        secret_store: app.secrets.as_ref().ok().map(|s| s.label().to_string()),
        auto_update: st.auto_update,
        self_update: selfupdate::enabled(),
        backup_before_update: !st.skip_auto_backup,
        client_version: client.as_ref().map(|c| c.0.clone()),
        client_interface: client.map(|c| c.1),
        recycle_label: recycle::label().into(),
        network: st.network.clone(),
        check_every_hours: st.check_every_hours,
        last_update_check: st.last_update_check,
    })
}

/// Every saved setting change goes through here: take the settings lock, reload
/// the file from disk, apply the change, save, then refresh this copy's view.
/// A second copy of the app cannot overwrite a change made in between.
async fn change_settings<R>(app: &App, change: impl FnOnce(&mut AppState) -> R) -> Result<R, String> {
    let lock = tokio::task::spawn_blocking(AppState::lock_settings).await.map_err(err)?.map_err(err)?;
    let mut fresh = AppState::load();
    let out = change(&mut fresh);
    fresh.save().map_err(err)?;
    // Another copy of the app may have changed the network settings too: the
    // gate follows whatever is now on disk.
    app.net.set_policy(fresh.network.clone());
    *app.state.lock().await = fresh;
    drop(lock);
    Ok(out)
}

#[tauri::command]
async fn find_installs(app: State<'_, Shared>) -> Result<Vec<WowInstall>, String> {
    let found = tokio::task::spawn_blocking(wow::find_installs).await.map_err(err)?;
    if app.state.lock().await.install_path.is_none() {
        if let Some(f) = preferred_forever(&found) {
            let path = f.path.clone();
            change_settings(&app, |st| {
                if st.install_path.is_none() {
                    st.install_path = Some(path.clone());
                }
            })
            .await?;
            logi!("auto-selected install {}", path);
        }
    }
    Ok(found)
}

fn folder_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// The live `_forever_` client beats the beta folder when both are present
/// (from 4 Nov 2026 most people will have both for a while).
fn preferred_forever(found: &[WowInstall]) -> Option<&WowInstall> {
    let forever = found.iter().filter(|i| i.flavor == "forever");
    forever.clone().find(|i| folder_name(&i.path) == "_forever_").or_else(|| forever.clone().next())
}

/// The managed folder is still the beta one and a live `_forever_` client
/// exists beside it: its path, unless the user already said "not now" for it.
#[tauri::command]
async fn live_folder_hint(app: State<'_, Shared>) -> Result<Option<String>, String> {
    let (current, dismissed) = {
        let st = app.state.lock().await;
        (st.install_path.clone(), st.dismissed_live_hint.clone())
    };
    let Some(current) = current else { return Ok(None) };
    if folder_name(&current) != "_classic_beta_" {
        return Ok(None);
    }
    let found = tokio::task::spawn_blocking(wow::find_installs).await.map_err(err)?;
    Ok(found
        .iter()
        .filter(|i| i.flavor == "forever" && folder_name(&i.path) == "_forever_")
        .map(|i| i.path.clone())
        .find(|p| dismissed.as_deref() != Some(p.as_str())))
}

#[tauri::command]
async fn dismiss_live_hint(app: State<'_, Shared>, path: String) -> Result<(), String> {
    change_settings(&app, |st| st.dismissed_live_hint = Some(path)).await
}

#[derive(Serialize)]
struct BackupResult {
    path: String,
    files: u64,
    bytes: u64,
}

/// Zip `<install>\WTF` into Documents\AddonForge backups. Read-only on WTF.
#[tauri::command]
async fn backup_wtf(app: State<'_, Shared>) -> Result<BackupResult, String> {
    do_backup(&app).await
}

async fn do_backup(app: &App) -> Result<BackupResult, String> {
    make_backup(app, false).await
}

/// One automatic backup per update round: Update all runs several updates in
/// parallel and only the first one inside this window makes a backup.
const AUTO_BACKUP_GAP_SECS: u64 = 15 * 60;
/// Automatic backups kept; older ones are deleted. Manual backups are never touched.
const AUTO_BACKUPS_KEPT: usize = 5;

/// Zip WTF before an update unless the user switched it off. Never blocks the
/// update: an update does not touch WTF, so a failed backup is logged and the
/// update goes ahead. Returns the archive path when one was made.
async fn auto_backup(app: &App) -> Option<String> {
    let now = state::now_secs();
    // Claim the round atomically (the settings file lock serialises parallel updates).
    let claimed = change_settings(app, |st| {
        if st.skip_auto_backup || now.saturating_sub(st.last_auto_backup) < AUTO_BACKUP_GAP_SECS {
            return false;
        }
        st.last_auto_backup = now;
        true
    })
    .await
    .unwrap_or(false);
    if !claimed {
        return None;
    }
    match make_backup(app, true).await {
        Ok(b) => {
            if let Some(dir) = Path::new(&b.path).parent() {
                prune_auto_backups(dir, AUTO_BACKUPS_KEPT);
            }
            Some(b.path)
        }
        Err(e) => {
            logi!("automatic WTF backup skipped: {e}");
            None
        }
    }
}

fn is_auto_backup(name: &str) -> bool {
    name.starts_with("WTF-") && name.contains("-auto-") && name.ends_with(".zip")
}

/// Delete all but the newest `keep` automatic backups (names sort by time).
fn prune_auto_backups(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut autos: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(is_auto_backup))
        .collect();
    autos.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    let excess = autos.len().saturating_sub(keep);
    for old in autos.into_iter().take(excess) {
        match std::fs::remove_file(&old) {
            Ok(()) => logi!("removed old automatic backup {}", old.display()),
            Err(e) => loge!("could not remove {}: {e}", old.display()),
        }
    }
}

async fn make_backup(app: &App, auto: bool) -> Result<BackupResult, String> {
    let install = current_install(app).await?;
    let src = Path::new(&install).join("WTF");
    if !src.is_dir() {
        return Err("No WTF folder in the game folder yet (start WoW once first)".into());
    }
    let mut flavor = folder_name(&install).trim_matches('_').to_string();
    if auto {
        flavor.push_str("-auto");
    }
    let stamp = chrono_stamp();
    let dir = dirs::document_dir().unwrap_or_else(AppState::dir).join("AddonForge backups");
    // Never overwrite an earlier backup from the same minute.
    let mut dest = dir.join(format!("WTF-{flavor}-{stamp}.zip"));
    let mut n = 2;
    while dest.exists() {
        dest = dir.join(format!("WTF-{flavor}-{stamp}-{n}.zip"));
        n += 1;
    }
    let d2 = dest.clone();
    let s = tokio::task::spawn_blocking(move || backup::zip_dir(&src, &d2)).await.map_err(err)?.map_err(err)?;
    logi!("backed up WTF to {} ({} files)", dest.display(), s.files);
    Ok(BackupResult { path: dest.to_string_lossy().to_string(), files: s.files, bytes: s.bytes })
}

/// `YYYYMMDD-HHMM` local-ish (UTC) stamp without pulling in a date crate.
fn chrono_stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = secs / 86400;
    let (h, m) = ((secs % 86400) / 3600, (secs % 3600) / 60);
    // Civil-from-days (Howard Hinnant), good for any date we will see.
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}{mo:02}{d:02}-{h:02}{m:02}")
}

#[tauri::command]
async fn open_backups_folder() -> Result<String, String> {
    let dir = dirs::document_dir().unwrap_or_else(AppState::dir).join("AddonForge backups");
    std::fs::create_dir_all(&dir).map_err(err)?;
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(err)?;
    Ok(dir.to_string_lossy().to_string())
}

#[tauri::command]
async fn set_install_path(app: State<'_, Shared>, path: String) -> Result<WowInstall, String> {
    let p = PathBuf::from(path.trim());
    let info = wow::describe_install(&p)
        .ok_or_else(|| "That folder doesn't look like a WoW product folder (expected e.g. _forever_ or _classic_beta_ with Interface/AddOns inside)".to_string())?;
    let path = info.path.clone();
    change_settings(&app, |st| st.install_path = Some(path)).await?;
    logi!("install set to {}", info.path);
    Ok(info)
}

#[tauri::command]
async fn set_prefs(
    app: State<'_, Shared>,
    allow_prerelease: Option<bool>,
    auto_update: Option<bool>,
    check_every_hours: Option<u32>,
    backup_before_update: Option<bool>,
) -> Result<(), String> {
    if let Some(h) = check_every_hours {
        if !state::CHECK_INTERVALS.contains(&h) {
            return Err(format!("{h} hours is not one of the check intervals Settings offers"));
        }
    }
    change_settings(&app, |st| {
        if let Some(v) = check_every_hours {
            st.check_every_hours = v;
            logi!("check_every_hours = {v}");
        }
        if let Some(v) = backup_before_update {
            st.skip_auto_backup = !v;
            logi!("backup_before_update = {v}");
        }
        if let Some(v) = allow_prerelease {
            st.allow_prerelease = v;
            logi!("allow_prerelease = {v}");
        }
        if let Some(v) = auto_update {
            st.auto_update = v;
            logi!("auto_update = {v}");
        }
    })
    .await
}

#[tauri::command]
async fn set_pin(app: State<'_, Shared>, key: String, pinned: bool) -> Result<(), String> {
    change_settings(&app, |st| {
        if pinned {
            st.pinned.insert(key);
        } else {
            st.pinned.remove(&key);
        }
    })
    .await
}

#[tauri::command]
async fn set_ignore(app: State<'_, Shared>, key: String, ignored: bool) -> Result<(), String> {
    change_settings(&app, |st| {
        if ignored {
            st.ignored.insert(key);
        } else {
            st.ignored.remove(&key);
        }
    })
    .await
}

async fn current_install(app: &App) -> Result<String, String> {
    let st = app.state.lock().await;
    st.install_path
        .clone()
        .ok_or_else(|| "No WoW install selected yet".to_string())
}

async fn scan_packages(app: &App) -> Result<Vec<Package>, String> {
    let install = current_install(app).await?;
    let addons = addons_dir(&install);
    let cat = catalog_cached(app).await;
    let (folders, flavor, client) = tokio::task::spawn_blocking(move || {
        let root = Path::new(&install);
        let flavor = wow::describe_install(root).map(|i| i.flavor).unwrap_or_default();
        (wow::scan_addons(root), flavor, wow::client_interface(root).map(|c| c.1))
    })
    .await
    .map_err(err)?;
    let mut folders = folders;
    apply_fingerprint_matches(&addons, &mut folders);
    let st = app.state.lock().await.clone();
    let mut pkgs = build_packages(&st, &cat, &folders);
    mark_wrong_edition(&mut pkgs, &folders, &flavor, client);
    for p in &mut pkgs {
        if let Some(Source::Curse(id)) = p.source {
            p.installed_curse_file =
                release_from_matches(&p.folders, id, |f| sources::curseforge::folder_match(&addons, f));
        }
    }
    Ok(pkgs)
}

/// The CurseForge release a package's fingerprints say is installed: only when
/// every one of its folders matched the same file of project `id`. A module
/// that did not change between releases can match the newest file while the
/// main folder is older, so one matching folder says nothing about the rest;
/// with anything less there is no answer and the version check goes by the
/// TOC as before. Never hides an update.
fn release_from_matches(
    folders: &[String],
    id: u64,
    lookup: impl Fn(&str) -> Option<sources::curseforge::FolderMatch>,
) -> Option<String> {
    let mut release: Option<String> = None;
    for folder in folders {
        let m = lookup(folder).filter(|m| m.mod_id == id)?;
        match &release {
            None => release = Some(m.file_name),
            Some(r) if *r == m.file_name => {}
            Some(_) => return None,
        }
    }
    release
}

/// Folders with no CurseForge id of their own get the one their fingerprint
/// matched (issue #8: addons installed by the CurseForge app rarely carry
/// `X-Curse-Project-ID`). Memory only; see `refresh_fingerprints`.
fn apply_fingerprint_matches(addons: &Path, folders: &mut [AddonFolder]) {
    if !sources::curseforge::available() {
        return;
    }
    apply_matches(folders, |f| sources::curseforge::folder_match(addons, f));
}

fn apply_matches(folders: &mut [AddonFolder], lookup: impl Fn(&str) -> Option<sources::curseforge::FolderMatch>) {
    for f in folders.iter_mut().filter(|f| f.curse.is_none()) {
        if let Some(m) = lookup(&f.folder) {
            f.curse = Some(m.mod_id);
        }
    }
}

/// Before an update check: fingerprint every folder that has no source and was
/// not installed by AddonForge, and ask CurseForge about them in ONE request.
async fn refresh_fingerprints(app: &App) {
    // Offline, or CurseForge switched off: no hashing and no request.
    if !sources::curseforge::available() || app.net.refusal(net::Purpose::CurseForge).is_some() {
        return;
    }
    let Ok(install) = current_install(app).await else { return };
    let cat = catalog_cached(app).await;
    let st = app.state.lock().await.clone();
    let dir = addons_dir(&install);
    let addons = dir.clone();
    let wanted = tokio::task::spawn_blocking(move || {
        let folders = wow::scan_addons(Path::new(&install));
        let pkgs = build_packages(&st, &cat, &folders);
        let mut out = Vec::new();
        let unknown = |p: &&Package| p.source.is_none() && p.curse_id.is_none() && !p.managed && !p.ignored;
        // QuestieDB too, unless we installed it: CurseForge ships it separately.
        let questie_db = |p: &&Package| !p.managed && p.folders.iter().any(|f| f.eq_ignore_ascii_case("QuestieDB"));
        for p in pkgs.iter().filter(|p| unknown(p) || questie_db(p)) {
            for f in p.folders.iter().filter(|f| unknown(&p) || f.eq_ignore_ascii_case("QuestieDB")) {
                if let Some(fp) = fingerprint::folder_fingerprint(&dir.join(f)) {
                    out.push((f.clone(), fp));
                }
            }
        }
        out
    })
    .await
    .unwrap_or_default();
    // Called even with nothing to ask: it drops the previous answer, so no
    // folder keeps a match this check did not confirm.
    match sources::curseforge::match_fingerprints(&app.net, &addons, &wanted).await {
        Ok(_) if wanted.is_empty() => {}
        Ok(n) => logi!("curseforge: fingerprints matched {n} of {} unknown folders", wanted.len()),
        Err(e) => loge!("curseforge fingerprints: {e}"),
    }
}

#[tauri::command]
async fn scan(app: State<'_, Shared>) -> Result<Vec<Package>, String> {
    scan_packages(&app).await
}

/// `at_launch`: the check the app runs by itself when it opens, which the user
/// can switch off (Settings, Network). Asked for by hand, it always runs.
#[tauri::command]
async fn check_updates(app: State<'_, Shared>, automatic: Option<bool>) -> Result<Vec<Package>, String> {
    if automatic.unwrap_or(false) {
        let (every, last) = {
            let st = app.state.lock().await;
            (st.check_every_hours, st.last_update_check)
        };
        if !app.net.policy().launch_check {
            logi!("automatic update check is switched off");
            return scan_packages(&app).await;
        }
        if !state::check_due(every, last, state::now_secs()) {
            logi!("automatic update check not due yet (every {every} h)");
            return scan_packages(&app).await;
        }
    }
    // Before the scan: a fingerprint match changes which addon a folder is.
    refresh_fingerprints(&app).await;
    let mut pkgs = scan_packages(&app).await?;
    let cat = catalog_cached(&app).await;
    check_all(app.inner().clone(), &mut pkgs, &cat).await;
    let n = pkgs.iter().filter(|p| p.status == "update").count();
    logi!("check: {} packages, {} updates", pkgs.len(), n);
    // Offline nothing was asked, so the next automatic check is still due.
    if !app.net.policy().offline {
        let now = state::now_secs();
        // The check itself worked: a settings file that cannot be written now
        // costs only an earlier next check, not this check's results.
        if let Err(e) = change_settings(&app, move |st| st.last_update_check = now).await {
            loge!("could not record the time of this update check: {e}");
        }
    }
    Ok(pkgs)
}

async fn install_from(
    app: &App,
    key: &str,
    src: &Source,
    asset_hint: Option<&str>,
    allow_non_forever: bool,
) -> Result<Installed, String> {
    install_reporting(app, key, src, asset_hint, allow_non_forever).await.map(|(rec, _)| rec)
}

/// Install, then hand the UI the refreshed row plus any helper scripts the
/// safety scan left out, so it can say so.
async fn install_package(
    app: &App,
    key: &str,
    src: &Source,
    asset_hint: Option<&str>,
    allow_non_forever: bool,
) -> Result<Package, String> {
    let (_, skipped) = install_reporting(app, key, src, asset_hint, allow_non_forever).await?;
    let mut p = refreshed(app, key).await?;
    p.skipped = skipped;
    Ok(p)
}

/// `install_from`, also returning the helper scripts left out of the zip.
async fn install_reporting(
    app: &App,
    key: &str,
    src: &Source,
    asset_hint: Option<&str>,
    allow_non_forever: bool,
) -> Result<(Installed, Vec<String>), String> {
    let install = current_install(app).await?;
    let addons = addons_dir(&install);
    let st = app.state.lock().await.clone();
    let cat = catalog_cached(app).await;
    let entry = entry_for_source(&cat, key, src);
    let opts = ResolveOpts {
        asset_hint,
        prerelease: st.allow_prerelease,
    };
    let remote = sources::resolve(&app.net, src, opts).await.map_err(|e| resolve_error(&e))?;
    let vouched = entry.and_then(|e| e.forever);
    // A source archive says nothing about flavours (forever = None); then the
    // catalogue's own verdict stands in for it.
    let not_forever = remote.forever == Some(false) || (remote.forever.is_none() && vouched == Some(false));
    if not_forever && !allow_non_forever && vouched != Some(true) {
        return Err("NOT_FOREVER".into());
    }
    // CurseForge's download links stay out of the log: nothing from its API but the
    // installed version is kept on disk.
    let shown_url = if matches!(src, Source::Curse(_)) { "(CurseForge download)" } else { remote.download_url.as_str() };
    logi!("install {key} from {} {} -> {shown_url}", src.label(), remote.version);
    // Staged outside the addons folder: the install lock and recovery never touch it.
    let tmp = downloads_dir();
    // CurseForge's CDN wants the API key on a download; no other source gets a header.
    let (auth, from_curse) = match src {
        Source::Curse(_) => (sources::curseforge::download_headers(&remote.download_url), true),
        _ => (Vec::new(), false),
    };
    // The hash the source published for this file. GitHub's update-check route
    // (`releases/latest/download/`) carries none, so one API request asks for
    // it now, when installing only. No hash published: HTTPS is the only check,
    // as before.
    let expected = match (&remote.hash, src) {
        (Some(h), _) => Some(h.clone()),
        (None, Source::Github(repo)) if remote.download_url.contains("/releases/latest/download/") => {
            sources::github::latest_asset_hash(&app.net, repo, &remote.filename).await
        }
        _ => None,
    };
    match &expected {
        Some(h) => logi!("install {key}: the download is checked against its published {}", h.label()),
        None => logi!("install {key}: no published hash for this file"),
    }
    let zip = install::download(&app.net, src.purpose(), &remote.download_url, &tmp, &remote.filename, &auth, expected.as_ref())
        .await
        .map_err(|e| {
            let msg = if from_curse { sources::curseforge::download_error(&e) } else { e.to_string() };
            loge!("download {key}: {msg}");
            msg
        })?;
    // From here to the saved state, the addons lock is held and the owners are read
    // from disk, so another copy of the app cannot change them in between.
    let lock = {
        let addons = addons.clone();
        tokio::task::spawn_blocking(move || install::lock_addons(&addons))
            .await
            .map_err(err)?
            .map_err(err)?
    };
    let fresh = state::AppState::load();
    let protected = if entry.map(|e| e.group_required_dependencies).unwrap_or(false) {
        let scan_path = install.clone();
        let folders = tokio::task::spawn_blocking(move || wow::scan_addons(Path::new(&scan_path)))
            .await
            .map_err(err)?;
        let packages = build_packages(&fresh, &cat, &folders);
        protected_package_folders(&fresh, &packages, key)
    } else {
        protected_package_folders(&fresh, &[], key)
    };
    let addons2 = addons.clone();
    // A zip install of the same addon gives way to its real source: see `takeover_plan`.
    let (placed, taken_over) = tokio::task::spawn_blocking(move || {
        install::place_planned(&zip, &addons2, |found| Ok(takeover_plan(&fresh, protected, found)))
    })
    .await
    .map_err(err)?
    .map_err(|e| {
        loge!("place {key}: {e}");
        e.to_string()
    })?;
    let rec = Installed {
        source: src.kind().into(),
        source_id: src.id(),
        version: remote.version.clone(),
        folders: placed.folders,
        installed_at: state::now_secs(),
    };
    let (key_owned, rec_saved, from) = (key.to_string(), rec.clone(), taken_over.clone());
    change_settings(app, move |st| record_taking_over(st, &key_owned, &rec_saved, from.as_deref())).await?;
    drop(lock);
    if let Some(old) = &taken_over {
        logi!("{key} replaces {old}, which was installed from a zip file");
    }
    logi!("installed {key} {} ({} folders)", rec.version, rec.folders.len());
    Ok((rec, placed.skipped))
}

/// The folder owners a download from a real source must not replace, and the
/// zip install it takes over, if any. A zip install gives way when it is the
/// only package owning any of the archive's folders and the archive holds
/// every one of its folders: that is the same addon arriving from somewhere
/// the app can update it from, so it takes the zip's place instead of being
/// refused (a zip's key need not match the source's, e.g. `folder:Foo` against
/// `github:owner/Foo`). Every other owner stays protected.
fn takeover_plan(
    st: &AppState,
    mut protected: HashMap<String, String>,
    found: &[install::Found],
) -> (HashMap<String, String>, Option<String>) {
    let targets: HashSet<String> = found.iter().map(|(_, name)| name.to_ascii_lowercase()).collect();
    let owners: HashSet<&String> = targets.iter().filter_map(|t| protected.get(t)).collect();
    let taken = match owners.into_iter().collect::<Vec<_>>().as_slice() {
        [only] => st
            .installed
            .get(*only)
            .filter(|rec| rec.source == LOCAL_SOURCE && rec.folders.iter().all(|f| targets.contains(&f.to_ascii_lowercase())))
            .map(|_| (*only).clone()),
        _ => None,
    };
    if let Some(old) = &taken {
        protected.retain(|_, owner| owner != old);
    }
    (protected, taken)
}

/// Save an install. When it took over a zip install, that record goes
/// (`record_install` moves all its folders to `key`) and its pin and ignore
/// carry over to `key`.
fn record_taking_over(st: &mut AppState, key: &str, rec: &Installed, taken_over: Option<&str>) {
    record_install(st, key, rec);
    if let Some(old) = taken_over.filter(|old| *old != key) {
        if st.pinned.remove(old) {
            st.pinned.insert(key.to_string());
        }
        if st.ignored.remove(old) {
            st.ignored.insert(key.to_string());
        }
    }
}

/// Which package a zip's folders are, the version their TOC gives, and the
/// catalogue entry if any. The key is the one the app already shows those
/// folders under (their managed owner, a catalogue entry, an id from the TOC,
/// else the folder name), so a pin carries over and a later install from a
/// real source takes over the same package. When the folders make several
/// packages, a catalogue one wins, then the one with the most folders.
fn local_identity(st: &AppState, cat: &Catalog, folders: &[AddonFolder]) -> Option<(String, String, Option<String>)> {
    let mut pkgs = build_packages(st, cat, folders);
    pkgs.sort_by_key(|p| (p.catalog_id.is_none(), std::cmp::Reverse(p.folders.len()), p.curse_id.is_none(), p.name.to_ascii_lowercase()));
    let chosen = pkgs.into_iter().next()?;
    let mine: Vec<&AddonFolder> =
        folders.iter().filter(|f| chosen.folders.iter().any(|c| c.eq_ignore_ascii_case(&f.folder))).collect();
    let usable = |v: &Option<String>| v.clone().filter(|v| !v.is_empty() && !v.starts_with('@'));
    let version = head_folder(&mine)
        .and_then(|f| usable(&f.version))
        .or_else(|| mine.iter().find_map(|f| usable(&f.version)))
        .unwrap_or_default();
    Some((chosen.key, version, chosen.catalog_id))
}

/// What a zip from disk is (its package key and version) and which folders
/// on disk belong to other packages and must not be replaced: the same
/// protection as a download of that package. Shared by the install and its
/// preview, so the preview refuses exactly what the install would.
fn local_plan(
    st: &AppState,
    cat: &Catalog,
    install: &str,
    read: &[AddonFolder],
) -> anyhow::Result<(HashMap<String, String>, String, String)> {
    let (key, version, catalog_id) =
        local_identity(st, cat, read).ok_or_else(|| anyhow::anyhow!("zip contains no addon folder"))?;
    let grouped = catalog_id
        .and_then(|id| cat.addons.iter().find(|e| e.id == id))
        .is_some_and(|e| e.group_required_dependencies);
    let protected = if grouped {
        let on_disk = wow::scan_addons(Path::new(install));
        protected_package_folders(st, &build_packages(st, cat, &on_disk), &key)
    } else {
        protected_package_folders(st, &[], &key)
    };
    Ok((protected, key, version))
}

/// One folder a zip would install, and what it would replace.
#[derive(Serialize, Clone, Debug, PartialEq)]
struct ZipFolder {
    name: String,
    /// What is in AddOns under that name now, in words; `None` when nothing is.
    replaces: Option<String>,
    /// The folder there now was not installed by AddonForge: replacing it
    /// deletes it (AUDIT O3), so the preview says so plainly.
    replaces_unmanaged: bool,
}

/// What installing a zip would do, worked out the way the install does it
/// and with nothing changed.
#[derive(Serialize, Clone, Debug)]
struct ZipPreview {
    /// The zip's file name.
    file: String,
    /// What it will be listed as in My addons.
    name: String,
    version: String,
    /// It has a TOC for Forever. When not, installing it is a choice to make.
    forever: bool,
    folders: Vec<ZipFolder>,
    /// SHA-256 of the zip as previewed. The install refuses a different file.
    sha256: String,
    /// The selected game in words ("WoW: Forever 1.60.1"), for the warning below.
    game: String,
    /// Folders whose TOCs list only other games' versions: WoW would list them
    /// as Incompatible. Each with what it was made for ("Retail 12.1.7").
    wrong_edition: Vec<WrongEdition>,
    /// Helper scripts the install will leave out (relative zip paths).
    skipped: Vec<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
struct WrongEdition {
    folder: String,
    made_for: Vec<String>,
}

/// The selected game in words, from its flavour and the client's version.
fn game_words(flavor: &str, client: Option<&(String, u32)>) -> String {
    match (client, flavor) {
        (Some((v, _)), "forever") => format!("WoW: Forever {v}"),
        (None, "forever") => "WoW: Forever".to_string(),
        (Some((v, _)), _) => format!("this game ({v})"),
        (None, _) => "this game".to_string(),
    }
}

/// The folders that don't fit the selected game, each with the editions its
/// TOCs name. A folder with no version information is not flagged.
fn wrong_edition(read: &[AddonFolder], flavor: &str, client: Option<u32>) -> Vec<WrongEdition> {
    read.iter()
        .filter(|af| wow::fits_game(af, flavor, client) == Some(false))
        .map(|af| {
            let mut made_for: Vec<String> = Vec::new();
            for n in &af.interfaces {
                let label = format!("{} {}", wow::edition_name(*n), wow::interface_version(*n));
                if !made_for.contains(&label) {
                    made_for.push(label);
                }
            }
            WrongEdition { folder: af.folder.clone(), made_for }
        })
        .collect()
}

/// Describe what is in AddOns under `folder` now, from a scan.
fn folder_now(pkgs: &[Package], folder: &str) -> Option<(String, bool)> {
    let p = pkgs.iter().find(|p| p.folders.iter().any(|f| f.eq_ignore_ascii_case(folder)))?;
    let what = match (&p.from_zip, p.managed) {
        (Some(zip), _) => format!("{} installed from a zip file ({zip})", p.name),
        (None, true) => format!("{} installed by AddonForge from {}", p.name, p.source_label.split(" · ").next().unwrap_or("its source")),
        (None, false) => format!("{}, not installed by AddonForge", p.name),
    };
    Some((what, !p.managed))
}

/// Place a zip from disk that has been staged at `staged`, and work out the
/// record to save for it. It goes through `install::place_planned`: the same
/// extraction limits, safety scan, name checks, rollback and placement as a
/// download. Only after those, and before anything moves, is it read: which
/// package it is, and whether it is for Forever. The caller holds the addons
/// lock and saves the record.
fn place_local_zip(
    staged: &Path,
    install: &str,
    file_name: &str,
    st: &AppState,
    cat: &Catalog,
    allow_non_forever: bool,
) -> Result<(String, Installed), String> {
    let (placed, (key, version)) = install::place_planned(staged, &addons_dir(install), |found| {
        let read: Vec<AddonFolder> = found.iter().filter_map(|(path, name)| wow::read_addon_dir(path, name)).collect();
        // A zip says nothing about flavours except through its TOCs.
        if !allow_non_forever && !read.iter().any(|f| f.supports_forever()) {
            anyhow::bail!("NOT_FOREVER");
        }
        let (protected, key, version) = local_plan(st, cat, install, &read)?;
        Ok((protected, (key, version)))
    })
    // The whole chain: "extract failed" alone would not say what was wrong.
    .map_err(|e| format!("{e:#}"))?;
    let rec = Installed {
        source: LOCAL_SOURCE.into(),
        source_id: file_name.to_string(),
        version,
        folders: placed.folders,
        installed_at: state::now_secs(),
    };
    Ok((key, rec))
}

/// Install a zip the user downloaded themselves (in a browser, for an addon
/// whose author allows no other app to download it). The zip is copied to the
/// downloads folder, then takes the path a download takes: the addons lock,
/// extraction limits, the safety scan, rollback and recovery. It is recorded
/// as managed, with source `local`, which the app never updates. Nothing is
/// fetched: the only network use is the catalogue, to name the package.
async fn install_local(
    app: &App,
    path: &Path,
    allow_non_forever: bool,
    previewed: Option<&str>,
) -> Result<(String, Installed), String> {
    let install = current_install(app).await?;
    let addons = addons_dir(&install);
    let cat = catalog_cached(app).await;
    let file_name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let staged = {
        let (src, tmp) = (path.to_path_buf(), downloads_dir());
        tokio::task::spawn_blocking(move || install::stage_local(&src, &tmp))
            .await
            .map_err(err)?
            .map_err(|e| format!("{e:#}"))?
    };
    // Installing what was previewed: the copy must be that same file.
    if let Some(want) = previewed {
        let (s, w, n) = (staged.clone(), want.to_string(), file_name.clone());
        let same = tokio::task::spawn_blocking(move || check_previewed(&s, &w, &n)).await.map_err(err)?;
        if let Err(e) = same {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    }
    logi!("install from a zip file: {file_name}");
    // From here to the saved state, the addons lock is held and the owners are read
    // from disk, so another copy of the app cannot change them in between.
    let lock = {
        let addons = addons.clone();
        tokio::task::spawn_blocking(move || install::lock_addons(&addons)).await.map_err(err).and_then(|r| r.map_err(err))
    };
    let lock = match lock {
        Ok(lock) => lock,
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    };
    let fresh = state::AppState::load();
    let (key, rec) = {
        let (install, name) = (install.clone(), file_name.clone());
        tokio::task::spawn_blocking(move || place_local_zip(&staged, &install, &name, &fresh, &cat, allow_non_forever))
            .await
            .map_err(err)?
            .map_err(|e| {
                if e != "NOT_FOREVER" {
                    loge!("place {file_name}: {e}");
                }
                e
            })?
    };
    let (key_owned, rec_saved) = (key.clone(), rec.clone());
    change_settings(app, move |st| record_install(st, &key_owned, &rec_saved)).await?;
    drop(lock);
    logi!("installed {key} {} from a zip file ({} folders)", rec.version, rec.folders.len());
    Ok((key, rec))
}

async fn refreshed(app: &App, key: &str) -> Result<Package, String> {
    let cat = catalog_cached(app).await;
    let mut pkgs = scan_packages(app).await?;
    let mut p = pkgs
        .drain(..)
        .find(|p| p.key == key)
        .ok_or_else(|| "Installed, but its folders didn't show up on rescan".to_string())?;
    resolve_into(app, &mut p, &cat).await;
    Ok(p)
}

#[tauri::command]
async fn update_package(
    app: State<'_, Shared>,
    key: String,
    allow_non_forever: Option<bool>,
) -> Result<Package, String> {
    let pkgs = scan_packages(&app).await?;
    let pkg = pkgs
        .into_iter()
        .find(|p| p.key == key)
        .ok_or_else(|| "Addon not found on disk any more".to_string())?;
    let src = update_source(&pkg)?;
    let cat = catalog_cached(&app).await;
    let (hint, _) = entry_hint(&cat, &pkg);
    auto_backup(&app).await;
    install_package(&app, &key, &src, hint.as_deref(), allow_non_forever.unwrap_or(false)).await
}

#[derive(Serialize, Clone)]
struct CatalogRow {
    #[serde(flatten)]
    entry: CatalogEntry,
    installed: bool,
    key: String,
    downloads: Option<u64>,
    updated_at: Option<String>,
    stat_source: Option<String>,
}

fn installed_catalog_ids(packages: Vec<Package>) -> Vec<String> {
    packages.into_iter().filter_map(|p| p.catalog_id).collect()
}

/// CurseForge's all-time download counts for catalogue entries that have a
/// CurseForge id, so "Most downloaded" ranks them alongside CurseForge's own
/// rows. One batched request (cached in memory for a few minutes, like every
/// CurseForge answer); nothing is written to disk.
#[tauri::command]
async fn catalog_curse_downloads(app: State<'_, Shared>) -> Result<HashMap<String, u64>, String> {
    // Offline or CurseForge switched off: no counts, and nothing is asked.
    if !sources::curseforge::available() || app.net.refusal(net::Purpose::CurseForge).is_some() {
        return Ok(HashMap::new());
    }
    let cat = catalog_cached(&app).await;
    let mut ids: Vec<u64> = cat.addons.iter().filter_map(|e| e.curse).collect();
    ids.sort_unstable();
    ids.dedup();
    if let Err(e) = sources::curseforge::prefetch(&app.net, &ids).await {
        loge!("curseforge catalogue counts: {e}");
    }
    Ok(cat
        .addons
        .iter()
        .filter_map(|e| {
            let m = sources::curseforge::cached_info(e.curse?)?;
            Some((e.id.clone(), m.download_count))
        })
        .collect())
}

/// Where each link-only catalogue entry's CurseForge link should go: the
/// exact Forever file when CurseForge's record is cached (it is after
/// `catalog_curse_downloads`), else the file list. No request of its own.
#[tauri::command]
async fn catalog_curse_links(app: State<'_, Shared>) -> Result<HashMap<String, sources::curseforge::GetLink>, String> {
    let cat = catalog_cached(&app).await;
    let prerelease = app.state.lock().await.allow_prerelease;
    let curse_usable = sources::curseforge::available();
    Ok(cat
        .addons
        .iter()
        .filter(|e| e.curse.is_some() && e.github.is_none() && e.wowi.is_none() && e.tukui.is_none() && (e.curse_locked || !curse_usable))
        .map(|e| (e.id.clone(), sources::curseforge::link_for(e.curse.unwrap(), e.url.as_deref(), prerelease)))
        .collect())
}

#[tauri::command]
async fn catalog_list(app: State<'_, Shared>, refresh: Option<bool>) -> Result<Vec<CatalogRow>, String> {
    if refresh.unwrap_or(false) {
        *app.catalog.lock().await = None;
        *app.stats.lock().await = None;
    }
    let cat = catalog_cached(&app).await;
    let stats = stats_cached(&app).await;
    let installed_ids = scan_packages(&app).await.map(installed_catalog_ids).unwrap_or_default();
    Ok(cat
        .addons
        .into_iter()
        .map(|e| {
            let key = format!("cat:{}", e.id);
            let st = stats.entries.get(&e.id);
            CatalogRow {
                installed: installed_ids.contains(&e.id),
                key,
                downloads: st.and_then(|s| s.downloads),
                updated_at: st.and_then(|s| s.updated_at.clone()),
                stat_source: st.map(|s| s.source.clone()).filter(|s| !s.is_empty()),
                entry: e,
            }
        })
        .collect())
}

#[derive(Serialize, Clone)]
struct BundleAddon {
    id: String,
    name: String,
    desc: String,
    installable: bool,
    needs_key: bool,
    installed: bool,
    forever: Option<bool>,
}

#[derive(Serialize, Clone)]
struct BundleView {
    id: String,
    name: String,
    desc: String,
    note: String,
    addons: Vec<BundleAddon>,
}

#[tauri::command]
async fn bundles(app: State<'_, Shared>) -> Result<Vec<BundleView>, String> {
    let cat = catalog_cached(&app).await;
    let installed_ids = scan_packages(&app).await.map(installed_catalog_ids).unwrap_or_default();
    Ok(cat
        .bundles
        .iter()
        .map(|b| BundleView {
            id: b.id.clone(),
            name: b.name.clone(),
            desc: b.desc.clone(),
            note: b.note.clone(),
            addons: b
                .addons
                .iter()
                .filter_map(|id| cat.addons.iter().find(|e| &e.id == id))
                .map(|e| {
                    let direct = e.github.is_some()
                        || e.wowi.is_some()
                        || e.tukui.is_some()
                        || (e.curse.is_some() && !e.curse_locked && sources::curseforge::available());
                    BundleAddon {
                        id: e.id.clone(),
                        name: e.name.clone(),
                        desc: e.desc.clone(),
                        installable: direct,
                        needs_key: false,
                        installed: installed_ids.contains(&e.id),
                        forever: e.forever,
                    }
                })
                .collect(),
        })
        .collect())
}

/// Icons for installed packages: own icon file, else GitHub avatar, else none.
#[tauri::command]
async fn package_icons(app: State<'_, Shared>, keys: Vec<String>) -> Result<HashMap<String, String>, String> {
    let install = current_install(&app).await?;
    let pkgs = scan_packages(&app).await?;
    let mut out = HashMap::new();
    for p in pkgs.into_iter().filter(|p| keys.contains(&p.key)) {
        let mut icon = None;
        if let Some(tex) = &p.icon_texture {
            let (inst, tex2) = (install.clone(), tex.clone());
            icon = icon_cached(&app, format!("local:{inst}|{tex2}"), async move {
                tokio::task::spawn_blocking(move || icons::local_icon(Path::new(&inst), &tex2)).await.ok().flatten()
            })
            .await;
        }
        if icon.is_none() {
            if let Some(Source::Github(repo)) = &p.source {
                if let Some(url) = icons::github_avatar_url(repo) {
                    icon = icon_cached(&app, format!("url:{url}"), icons::remote_icon(&app.net, &url)).await;
                }
            }
        }
        if let Some(i) = icon {
            out.insert(p.key, i);
        }
    }
    Ok(out)
}

/// Icons for catalogue entries: explicit `icon` URL, else GitHub avatar.
#[tauri::command]
async fn catalog_icons(app: State<'_, Shared>, ids: Vec<String>) -> Result<HashMap<String, String>, String> {
    let cat = catalog_cached(&app).await;
    let mut out = HashMap::new();
    for e in cat.addons.iter().filter(|e| ids.contains(&e.id)) {
        let url = e
            .icon
            .clone()
            .or_else(|| e.github.as_deref().and_then(icons::github_avatar_url));
        let Some(url) = url else { continue };
        if let Some(i) = icon_cached(&app, format!("url:{url}"), icons::remote_icon(&app.net, &url)).await {
            out.insert(e.id.clone(), i);
        }
    }
    Ok(out)
}

/// Longer description + preview image for the details window. GitHub only
/// for now (README excerpt and its first screenshot); other sources return
/// nothing and the UI shows the catalogue description and a link.
#[tauri::command]
async fn addon_details(app: State<'_, Shared>, id: String, curse: Option<u64>) -> Result<icons::Details, String> {
    let cat = catalog_cached(&app).await;
    let entry = cat.addons.iter().find(|e| e.id == id);
    if let Some(repo) = entry.and_then(|e| e.github.as_ref()) {
        return Ok(icons::github_details(&app.net, repo).await);
    }
    // CurseForge: the catalogue's id, else the one the installed row carries.
    let Some(curse) = entry.and_then(|e| e.curse).or(curse) else { return Ok(icons::Details::default()) };
    if !sources::curseforge::available() {
        return Ok(icons::Details::default());
    }
    let prerelease = app.state.lock().await.allow_prerelease;
    match sources::curseforge::changelog(&app.net, curse, prerelease).await {
        Ok(Some(c)) => Ok(curse_details(c)),
        Ok(None) => Ok(icons::Details::default()),
        Err(e) => {
            logi!("CurseForge changelog for {curse}: {e}");
            Ok(icons::Details::default())
        }
    }
}

fn curse_details(c: sources::curseforge::Changelog) -> icons::Details {
    let text = icons::release_notes(&sources::curseforge::changelog_text(&c.html));
    icons::Details {
        summary: Some(c.summary).filter(|s| !s.is_empty()),
        image: None,
        changelog: Some(text).filter(|t| !t.is_empty()),
        changelog_version: Some(c.version).filter(|v| !v.is_empty()),
    }
}

/// One CurseForge search result, trimmed to what the Find addons list shows.
#[derive(Serialize, Clone)]
struct CurseRow {
    id: u64,
    name: String,
    summary: String,
    authors: String,
    /// CurseForge's first category for the project, for the list's Category column.
    category: String,
    downloads: u64,
    url: String,
    /// False when the author only distributes through CurseForge's own app,
    /// or there is no Forever file.
    installable: bool,
    /// Why it isn't installable, for the row to say: "author" (opted out of
    /// other apps) or "no-forever". `None` when it is installable.
    link_reason: Option<&'static str>,
    /// Catalogue id when this project is already listed (so its row is preferred).
    catalog_id: Option<String>,
    installed: bool,
}

#[derive(Serialize, Clone)]
struct CurseSearch {
    rows: Vec<CurseRow>,
    /// How many Forever addons CurseForge has for this query (all of them when empty).
    total: u64,
}

/// One page (50) of CurseForge's Forever addons: text filter (empty = all),
/// sort, category id, offset. Results live in memory only.
#[tauri::command]
async fn curse_search(
    app: State<'_, Shared>,
    query: String,
    sort: Option<String>,
    category: Option<u64>,
    index: Option<u32>,
) -> Result<CurseSearch, String> {
    if !sources::curseforge::available() {
        return Err(sources::curseforge::NO_KEY.into());
    }
    let page = sources::curseforge::Page {
        query,
        sort: sources::curseforge::Sort::parse(sort.as_deref().unwrap_or("")),
        category,
        index: index.unwrap_or(0),
        limit: 50,
    };
    let (mods, total) = sources::curseforge::search_page(&app.net, &page).await.map_err(err)?;
    let cat = catalog_cached(&app).await;
    let st = app.state.lock().await.clone();
    let have: Vec<Package> = scan_packages(&app).await.unwrap_or_default();
    let rows: Vec<CurseRow> = mods
        .into_iter()
        .map(|m| {
            let entry = cat.addons.iter().find(|e| e.curse == Some(m.id));
            let link_reason = curse_link_reason(&sources::curseforge::pick_file(&m, st.allow_prerelease));
            let installable = link_reason.is_none();
            let installed = have.iter().any(|p| {
                p.curse_id == Some(m.id)
                    || matches!(&p.source, Some(Source::Curse(c)) if *c == m.id)
                    || entry.map(|e| p.catalog_id.as_deref() == Some(e.id.as_str())).unwrap_or(false)
            });
            CurseRow {
                id: m.id,
                name: m.name.clone(),
                summary: m.summary.clone(),
                authors: m.authors.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", "),
                category: m.categories.first().map(|c| c.name.clone()).unwrap_or_default(),
                downloads: m.download_count,
                // Rows we can't install link to the exact Forever file, not the
                // project page whose main Download button is often Retail.
                url: if installable {
                    if m.links.website_url.is_empty() { sources::curseforge::project_url(m.id) } else { m.links.website_url.clone() }
                } else {
                    sources::curseforge::get_link(&m, st.allow_prerelease)
                        .unwrap_or_else(|| sources::curseforge::fallback_link(m.id, Some(&m.links.website_url)))
                        .url
                },
                installable,
                link_reason,
                catalog_id: entry.map(|e| e.id.clone()),
                installed,
            }
        })
        .collect();
    Ok(CurseSearch { rows, total })
}

/// Install a CurseForge project by id (from search). Catalogue entries that
/// carry the same id keep their catalogue identity.
#[tauri::command]
async fn install_curse(
    app: State<'_, Shared>,
    id: u64,
    allow_non_forever: Option<bool>,
) -> Result<Package, String> {
    if !sources::curseforge::available() {
        return Err(sources::curseforge::NO_KEY.into());
    }
    let cat = catalog_cached(&app).await;
    let st = app.state.lock().await.clone();
    let src = Source::Curse(id);
    let key = key_for_source(&cat, &st, &src, None);
    install_package(&app, &key, &src, None, allow_non_forever.unwrap_or(false)).await
}

/// What the UI needs after the CurseForge key changed.
#[derive(Serialize)]
struct CurseKeyState {
    has_curse: bool,
    curse_key: sources::curseforge::KeyOrigin,
}

fn curse_key_state() -> CurseKeyState {
    CurseKeyState { has_curse: sources::curseforge::available(), curse_key: sources::curseforge::key_origin() }
}

fn secret_store(app: &App) -> Result<Arc<secrets::Secrets>, String> {
    app.secrets.clone().map_err(|e| format!("This PC's credential store can't be used, so the key can't be kept safely: {e}"))
}

/// Save the user's own CurseForge API key. It is checked, tested against
/// CurseForge once, and only then stored, in the OS credential store and
/// nowhere else. Neither the key nor any part of it is logged.
async fn save_curse_key(app: &App, key: &str) -> Result<CurseKeyState, String> {
    let key = sources::curseforge::checked_key(key)?;
    let store = secret_store(app)?;
    sources::curseforge::verify_key(&app.net, &key).await?;
    let stored = key.clone();
    let label = store.label();
    tokio::task::spawn_blocking(move || store.set(secrets::CURSEFORGE_KEY, &stored))
        .await
        .map_err(err)?
        .map_err(|e| format!("CurseForge accepted the key, but it could not be saved: {e}"))?;
    sources::curseforge::set_user_key(Some(key));
    logi!("curseforge: the user's own API key was tested and saved in {label}");
    Ok(curse_key_state())
}

/// Forget the user's own CurseForge API key. A built-in key, if this build
/// has one, takes over again.
async fn forget_curse_key(app: &App) -> Result<CurseKeyState, String> {
    let store = secret_store(app)?;
    let had_one = sources::curseforge::key_origin() == sources::curseforge::KeyOrigin::User;
    tokio::task::spawn_blocking(move || store.delete(secrets::CURSEFORGE_KEY))
        .await
        .map_err(err)?
        .map_err(|e| format!("The key could not be removed: {e}"))?;
    sources::curseforge::set_user_key(None);
    if had_one {
        logi!("curseforge: the user's own API key was removed");
    }
    Ok(curse_key_state())
}

#[tauri::command]
async fn set_curse_key(app: State<'_, Shared>, key: String) -> Result<CurseKeyState, String> {
    save_curse_key(&app, &key).await
}

#[tauri::command]
async fn clear_curse_key(app: State<'_, Shared>) -> Result<CurseKeyState, String> {
    forget_curse_key(&app).await
}

/// The source the user picked in the Find addons row ("github", "curse",
/// "wago", "wowi", "tukui"), checked against what the entry actually offers.
fn chosen_source(e: &CatalogEntry, kind: &str) -> Result<Source, String> {
    let missing = || format!("{kind} isn't listed as a source for {}", e.name);
    match kind {
        "github" => e.github.clone().map(Source::Github).ok_or_else(missing),
        "curse" => {
            if !sources::curseforge::available() {
                return Err(sources::curseforge::NO_KEY.into());
            }
            if e.curse_locked {
                return Err(format!("{}'s author lets only CurseForge's own app download it, so AddonForge can't install it", e.name));
            }
            e.curse.map(Source::Curse).ok_or_else(missing)
        }
        "wago" => Err("Wago isn't a source any more: its updater keys are Patreon-only".into()),
        "wowi" => e.wowi.map(Source::Wowi).ok_or_else(missing),
        "tukui" => e.tukui.clone().map(Source::Tukui).ok_or_else(missing),
        other => Err(format!("Unknown source {other}")),
    }
}

#[tauri::command]
async fn install_catalog(
    app: State<'_, Shared>,
    id: String,
    allow_non_forever: Option<bool>,
    source: Option<String>,
) -> Result<Package, String> {
    let cat = catalog_cached(&app).await;
    let e = cat
        .addons
        .iter()
        .find(|e| e.id == id)
        .cloned()
        .ok_or_else(|| "Not in the catalogue".to_string())?;
    let st = app.state.lock().await.clone();
    let src = match source.as_deref().filter(|s| !s.is_empty()) {
        Some(kind) => chosen_source(&e, kind)?,
        None => pick_source(Some(&e), &AddonFolder::default(), None)
            .ok_or_else(|| "This catalogue entry has no downloadable source".to_string())?,
    };
    let key = key_for_source(&cat, &st, &src, None);
    install_package(&app, &key, &src, e.asset_hint.as_deref(), allow_non_forever.unwrap_or(false)).await
}

/// Install straight from a source the user typed or imported.
#[tauri::command]
async fn install_source(
    app: State<'_, Shared>,
    source: Source,
    key: Option<String>,
    allow_non_forever: Option<bool>,
) -> Result<Package, String> {
    let source = sources::checked_source(source)?;
    let cat = catalog_cached(&app).await;
    let st = app.state.lock().await.clone();
    let key = key_for_source(&cat, &st, &source, key.as_deref());
    install_package(&app, &key, &source, None, allow_non_forever.unwrap_or(false)).await
}

/// Install a zip the user picked or dropped on the window. See `install_local`.
/// What installing this zip would do, without doing it: the addon it is, the
/// folders it adds or replaces (and whose they are), whether it is for
/// Forever, and the hash the install will hold it to. Refuses, with the
/// install's own words, what the install would refuse.
#[tauri::command]
async fn preview_zip(app: State<'_, Shared>, path: String) -> Result<ZipPreview, String> {
    preview_local(&app, Path::new(&path)).await
}

async fn preview_local(app: &App, path: &Path) -> Result<ZipPreview, String> {
    let install = current_install(app).await?;
    let cat = catalog_cached(app).await;
    let pkgs = scan_packages(app).await?;
    let st = AppState::load();
    let src = path.to_path_buf();
    tokio::task::spawn_blocking(move || preview_zip_file(&src, &downloads_dir(), &install, &st, &cat, &pkgs))
        .await
        .map_err(err)?
        .map_err(|e| format!("{e:#}"))
}

/// The work of a preview. A copy of `src` is staged in `tmp`, as an install
/// takes one, and looked into there; both are gone afterwards.
fn preview_zip_file(
    src: &Path,
    tmp: &Path,
    install: &str,
    st: &AppState,
    cat: &Catalog,
    pkgs: &[Package],
) -> anyhow::Result<ZipPreview> {
    let file = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let addons = addons_dir(install);
    let staged = install::stage_local(src, tmp)?;
    let looked = (|| {
        let sha256 = install::sha256_file(&staged)?;
        let root = Path::new(install);
        let flavor = wow::describe_install(root).map(|i| i.flavor).unwrap_or_default();
        let client = wow::client_interface(root);
        install::inspect(&staged, tmp, |found, skipped| {
            let read: Vec<AddonFolder> = found.iter().filter_map(|(p, n)| wow::read_addon_dir(p, n)).collect();
            let forever = read.iter().any(|f| f.supports_forever());
            let wrong = wrong_edition(&read, &flavor, client.as_ref().map(|c| c.1));
            let (protected, key, version) = local_plan(st, cat, install, &read)?;
            let mut folders = Vec::new();
            for (_, name) in found {
                let exists = addons.join(name).exists();
                // The install's own refusal, before the user is asked anything.
                if exists {
                    if let Some(owner) = protected.get(&name.to_ascii_lowercase()) {
                        anyhow::bail!("cannot replace addon folder {name}: it belongs to {owner}");
                    }
                }
                let now = if exists { folder_now(pkgs, name).or_else(|| Some((format!("a folder named {name}"), true))) } else { None };
                folders.push(ZipFolder {
                    name: name.clone(),
                    replaces_unmanaged: now.as_ref().is_some_and(|(_, unmanaged)| *unmanaged),
                    replaces: now.map(|(what, _)| what),
                });
            }
            let name = cat
                .addons
                .iter()
                .find(|e| key.strip_prefix("cat:") == Some(e.id.as_str()))
                .map(|e| e.name.clone())
                .or_else(|| read.first().map(|f| f.title.clone()))
                .unwrap_or_else(|| file.clone());
            Ok(ZipPreview {
                file: file.clone(),
                name,
                version,
                forever,
                folders,
                sha256: sha256.clone(),
                game: game_words(&flavor, client.as_ref()),
                wrong_edition: wrong,
                skipped: skipped.to_vec(),
            })
        })
    })();
    let _ = std::fs::remove_file(&staged);
    looked
}

/// The staged copy is the file that was previewed, or the install stops.
fn check_previewed(staged: &Path, previewed: &str, file_name: &str) -> Result<(), String> {
    match install::sha256_file(staged) {
        Ok(got) if got == previewed => Ok(()),
        _ => Err(format!(
            "{file_name} changed after its preview, so nothing was installed. Install it again to see what it holds now."
        )),
    }
}

/// `sha256`: the hash `preview_zip` reported. The install refuses a zip that
/// changed since. Without it (the command line), no preview is held to.
#[tauri::command]
async fn install_zip(
    app: State<'_, Shared>,
    path: String,
    allow_non_forever: Option<bool>,
    sha256: Option<String>,
) -> Result<Package, String> {
    let (key, _) = install_local(&app, Path::new(&path), allow_non_forever.unwrap_or(false), sha256.as_deref()).await?;
    let mut p = refreshed(&app, &key).await?;
    // What CurseForge lists for it, if this run's update check already asked.
    // No request is made here.
    if p.status == "local" {
        let prerelease = app.state.lock().await.allow_prerelease;
        curse_listing_into(&mut p, prerelease);
    }
    Ok(p)
}

#[tauri::command]
async fn install_github(
    app: State<'_, Shared>,
    repo: String,
    allow_non_forever: Option<bool>,
) -> Result<Package, String> {
    let repo = sources::parse_github_repo(&repo)
        .ok_or_else(|| "Enter a GitHub repo as owner/name or paste its URL".to_string())?;
    // If the catalogue knows this source, retain its package identity.
    let cat = catalog_cached(&app).await;
    let src = Source::Github(repo);
    let st = app.state.lock().await.clone();
    let key = key_for_source(&cat, &st, &src, None);
    install_package(&app, &key, &src, None, allow_non_forever.unwrap_or(false)).await
}

#[tauri::command]
async fn remove_package(
    app: State<'_, Shared>,
    key: String,
    recycle: Option<bool>,
) -> Result<Vec<String>, String> {
    let install = current_install(&app).await?;
    let pkgs = scan_packages(&app).await?;
    let pkg = pkgs
        .iter()
        .find(|p| p.key == key)
        .cloned()
        .ok_or_else(|| "Addon not found".to_string())?;
    let addons = addons_dir(&install);
    // Read the owners from disk under the same lock as installs, so a removal
    // cannot race an install from another copy of the app.
    let lock = {
        let a = addons.clone();
        tokio::task::spawn_blocking(move || install::lock_addons(&a))
            .await
            .map_err(err)?
            .map_err(err)?
    };
    // Check ownership again under the lock: only folders the saved record still
    // assigns to this package are removed.
    let saved = state::AppState::load();
    let owned = saved.installed.get(&key).map(|i| i.folders.clone()).unwrap_or_default();
    let to_remove: Vec<String> = pkg
        .folders
        .iter()
        .filter(|f| owned.iter().any(|o| o.eq_ignore_ascii_case(f)))
        .cloned()
        .collect();
    if to_remove.is_empty() {
        // Nothing of this addon was put there by us, so it is not ours to
        // delete outright: it goes to the Recycle Bin, and only when the
        // caller has asked the user that question.
        if !recycle.unwrap_or(false) {
            return Err("That addon is no longer recorded as installed by this copy, so nothing was removed".into());
        }
        let protected = protected_package_folders(&saved, &pkgs, &key);
        if let Some((folder, owner)) = pkg
            .folders
            .iter()
            .find_map(|f| protected.get(&f.to_ascii_lowercase()).map(|o| (f.clone(), o.clone())))
        {
            return Err(format!(
                "The {folder} folder belongs to another addon ({owner}), so nothing was removed"
            ));
        }
        let folders = pkg.folders.clone();
        let gone = tokio::task::spawn_blocking(move || install::recycle_folders_locked(&addons, &folders))
            .await
            .map_err(err)?
            .map_err(|e| e.to_string())?;
        let key_owned = key.clone();
        change_settings(&app, move |st| {
            st.pinned.remove(&key_owned);
            st.ignored.remove(&key_owned);
        })
        .await?;
        drop(lock);
        logi!("moved {key} to the {}: {:?}", recycle::label(), gone);
        return Ok(gone);
    }
    let gone = tokio::task::spawn_blocking(move || install::remove_folders_locked(&addons, &to_remove))
        .await
        .map_err(err)?
        .map_err(err)?;
    let key_owned = key.clone();
    change_settings(&app, move |st| {
        st.installed.remove(&key_owned);
        st.pinned.remove(&key_owned);
        st.ignored.remove(&key_owned);
    })
    .await?;
    drop(lock);
    logi!("removed {key}: {:?}", gone);
    Ok(gone)
}

#[tauri::command]
async fn open_addons_folder(app: State<'_, Shared>) -> Result<String, String> {
    let install = current_install(&app).await?;
    let dir = addons_dir(&install);
    std::fs::create_dir_all(&dir).map_err(err)?;
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(err)?;
    Ok(dir.to_string_lossy().to_string())
}

#[tauri::command]
async fn open_log() -> Result<String, String> {
    let p = log::path();
    if !p.exists() {
        std::fs::write(&p, "").map_err(err)?;
    }
    tauri_plugin_opener::reveal_item_in_dir(&p).map_err(err)?;
    Ok(p.to_string_lossy().to_string())
}

// ---------------------------------------------------------------- import / export

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ExportItem {
    name: String,
    key: String,
    #[serde(default)]
    source: Option<Source>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ExportFile {
    addonforge: u32,
    flavor: String,
    exported: u64,
    addons: Vec<ExportItem>,
}

async fn export_data(app: &App) -> Result<ExportFile, String> {
    let pkgs = scan_packages(app).await?;
    Ok(ExportFile {
        addonforge: 1,
        flavor: "forever".into(),
        exported: state::now_secs(),
        addons: pkgs
            .into_iter()
            .filter(|p| !p.ignored)
            .map(|p| ExportItem {
                name: p.name,
                key: p.key,
                source: p.source,
                version: p.installed_version,
                folders: p.folders,
            })
            .collect(),
    })
}

#[tauri::command]
async fn export_list(app: State<'_, Shared>, path: String) -> Result<usize, String> {
    let data = export_data(&app).await?;
    let n = data.addons.len();
    std::fs::write(&path, serde_json::to_vec_pretty(&data).map_err(err)?).map_err(err)?;
    logi!("exported {n} addons to {path}");
    Ok(n)
}

#[derive(Serialize, Clone)]
struct ImportRow {
    name: String,
    key: String,
    source: Option<Source>,
    installed: bool,
    installable: bool,
    why: String,
}

#[tauri::command]
async fn import_list(app: State<'_, Shared>, path: String) -> Result<Vec<ImportRow>, String> {
    let bytes = std::fs::read(&path).map_err(err)?;
    let file: ExportFile = serde_json::from_slice(&bytes).map_err(|e| format!("not an AddonForge list: {e}"))?;
    import_plan(&app, file).await
}

/// What an imported list would do: which addons are already here, which can be
/// installed and why the rest can't. Untrusted input: every source is checked.
async fn import_plan(app: &App, file: ExportFile) -> Result<Vec<ImportRow>, String> {
    let have: Vec<String> = scan_packages(app).await?.into_iter().map(|p| p.key).collect();
    let cat = catalog_cached(app).await;
    let st = app.state.lock().await.clone();
    Ok(file
        .addons
        .into_iter()
        .map(|it| {
            let key = it.source.as_ref().map(|src| key_for_source(&cat, &st, src, Some(&it.key)))
                .unwrap_or(it.key);
            let installed = have.contains(&key);
            let (installable, why) = match it.source.clone().map(sources::checked_source) {
                None => (false, "no source (probably CurseForge-only or a personal addon)".into()),
                Some(Err(why)) => (false, why),
                Some(Ok(_)) => (true, String::new()),
            };
            ImportRow { name: it.name, key, source: it.source, installed, installable, why }
        })
        .collect())
}

// ---------------------------------------------------------------- network

/// Save the network settings; the gate applies them to the next request.
/// Turning the catalogue or totals back on (or leaving offline mode) drops
/// the copies held for this run, so the next look fetches them again.
#[tauri::command]
async fn set_network(app: State<'_, Shared>, network: net::Policy) -> Result<net::Policy, String> {
    let before = app.net.policy();
    let saved = network.clone();
    change_settings(&app, move |st| st.network = saved).await?;
    logi!("network settings: {}", network.summary());
    let reread = |p: &net::Policy, f: fn(&net::Policy) -> bool| !p.offline && f(p);
    if reread(&network, |p| p.catalogue) && !reread(&before, |p| p.catalogue) {
        *app.catalog.lock().await = None;
    }
    if reread(&network, |p| p.stats) && !reread(&before, |p| p.stats) {
        *app.stats.lock().await = None;
    }
    // Icons refused under the old settings are remembered as missing for this
    // run; forget them so they can load now. The disk cache stays.
    if network != before {
        app.icon_cache.lock().await.clear();
    }
    Ok(network)
}

/// What the gate sent and refused since the app started. In memory only.
#[tauri::command]
fn network_activity(app: State<'_, Shared>) -> net::Snapshot {
    app.net.snapshot()
}

// ---------------------------------------------------------------- share codes
//
// The addon list as one line of text people can paste into Discord: "AF1:"
// + base64url(deflate(JSON)). Names, keys and sources only (no versions,
// folders or settings). Nothing goes to a server; pasting a code shows the
// same plan as importing a file, and nothing installs until the user says so.

const SHARE_PREFIX: &str = "AF1:";
const SHARE_MAX_CHARS: usize = 64 * 1024;
const SHARE_MAX_JSON: u64 = 512 * 1024;
const SHARE_MAX_ADDONS: usize = 500;

fn encode_share(file: &ExportFile) -> Result<String, String> {
    use base64::Engine;
    use std::io::Write;
    let json = serde_json::to_vec(file).map_err(err)?;
    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(&json).map_err(err)?;
    let packed = z.finish().map_err(err)?;
    Ok(format!("{SHARE_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(packed)))
}

fn decode_share(code: &str) -> Result<ExportFile, String> {
    use base64::Engine;
    use std::io::Read;
    const BAD: &str = "That isn't an AddonForge share code (they start with AF1:)";
    let code: String = code.trim().trim_matches('`').chars().filter(|c| !c.is_whitespace()).collect();
    // A pasted share link: the code is everything after the last #, and some
    // chat apps escape its colon.
    let code = code.rsplit('#').next().unwrap_or_default().to_string();
    let code = match code.get(..6) {
        Some(p) if p.eq_ignore_ascii_case("AF1%3A") => format!("{SHARE_PREFIX}{}", &code[6..]),
        _ => code,
    };
    if code.len() > SHARE_MAX_CHARS {
        return Err("That share code is too long".into());
    }
    let body = code
        .get(..SHARE_PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(SHARE_PREFIX))
        .map(|_| &code[SHARE_PREFIX.len()..])
        .ok_or(BAD)?;
    let packed = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body.trim_end_matches('=')).map_err(|_| BAD)?;
    let mut json = Vec::new();
    flate2::read::DeflateDecoder::new(&packed[..])
        .take(SHARE_MAX_JSON + 1)
        .read_to_end(&mut json)
        .map_err(|_| "That share code is damaged (was it copied in full?)")?;
    if json.len() as u64 > SHARE_MAX_JSON {
        return Err("That share code is too big".into());
    }
    let file: ExportFile = serde_json::from_slice(&json).map_err(|_| "That share code is damaged (was it copied in full?)")?;
    if file.addons.len() > SHARE_MAX_ADDONS {
        return Err("That share code lists too many addons".into());
    }
    Ok(file)
}

#[derive(Serialize)]
struct ShareCode {
    code: String,
    link: String,
    count: usize,
}

#[tauri::command]
async fn share_code(app: State<'_, Shared>) -> Result<ShareCode, String> {
    let mut data = export_data(&app).await?;
    for a in &mut data.addons {
        a.version = None;
        a.folders.clear();
    }
    let count = data.addons.len();
    let code = encode_share(&data)?;
    // The fork publishes no website to show a code to people without the app,
    // so the link is the code itself.
    Ok(ShareCode { link: code.clone(), code, count })
}

#[tauri::command]
async fn import_code(app: State<'_, Shared>, code: String) -> Result<Vec<ImportRow>, String> {
    import_plan(&app, decode_share(&code)?).await
}

// ---------------------------------------------------------------- self-update

#[tauri::command]
async fn check_self_update(app: State<'_, Shared>) -> Result<selfupdate::SelfUpdate, String> {
    let url = std::env::var("ADDONFORGE_UPDATE_URL").ok();
    let mut r = selfupdate::check(&app.net, url.as_deref()).await;
    if !r.enabled {
        // No update channel in this build: nothing was asked, nothing to report.
        return Ok(r);
    }
    let st = app.state.lock().await;
    if st.skip_self_update.as_deref() == Some(r.tag.as_str()) {
        r.available = false;
    }
    if let Some(e) = &r.error {
        logi!("self-update check: {e}");
    } else {
        logi!("self-update check: latest {} (available: {})", r.tag, r.available);
    }
    Ok(r)
}

#[tauri::command]
async fn skip_self_update(app: State<'_, Shared>, tag: String) -> Result<(), String> {
    change_settings(&app, |st| st.skip_self_update = Some(tag)).await
}

#[cfg(windows)]
#[tauri::command]
async fn apply_self_update(app: State<'_, Shared>, handle: tauri::AppHandle) -> Result<String, String> {
    let url = std::env::var("ADDONFORGE_UPDATE_URL").ok();
    let r = selfupdate::check(&app.net, url.as_deref()).await;
    if !r.enabled {
        return Err(selfupdate::OFF.into());
    }
    let latest = r.latest.ok_or_else(|| r.error.unwrap_or_else(|| "no update info".into()))?;
    if !r.available {
        return Err("Already up to date".into());
    }
    let new_exe = selfupdate::apply(&app.net, &latest).await.map_err(|e| {
        loge!("self-update: {e}");
        e.to_string()
    })?;
    let h = handle.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        h.exit(0);
    });
    Ok(new_exe.to_string_lossy().to_string())
}

/// Not Windows: releases only carry a Windows exe, so open the releases
/// page instead and keep running. "browser" tells the UI which happened.
#[cfg(not(windows))]
#[tauri::command]
async fn apply_self_update() -> Result<String, String> {
    if !selfupdate::enabled() {
        return Err(selfupdate::OFF.into());
    }
    tauri_plugin_opener::open_url(selfupdate::RELEASES_URL, None::<&str>).map_err(err)?;
    Ok("browser".into())
}

/// First launch of a newer build: return that build's release notes once.
/// Never on a fresh install (nothing to compare with), never for dev builds.
#[derive(Serialize)]
struct WhatsNew {
    version: String,
    build: u32,
    notes: String,
}

/// Every build's note between the one last seen and the one running, oldest
/// first, each headed by its build number when there is more than one.
/// Falls back to the single current note (older manifests have no history).
fn whats_new_text(l: &selfupdate::Latest, last_seen: u32, current: u32) -> String {
    let mut entries: Vec<&selfupdate::HistoryNote> = l
        .history
        .iter()
        .filter(|h| h.build <= current && (last_seen == 0 || h.build > last_seen) && !h.notes.trim().is_empty())
        .collect();
    entries.sort_by_key(|h| h.build);
    entries.dedup_by_key(|h| h.build);
    if last_seen == 0 {
        entries.retain(|h| h.build == current);
    }
    if entries.is_empty() {
        return l.notes.clone();
    }
    if entries.len() == 1 {
        return entries[0].notes.clone();
    }
    entries
        .iter()
        .map(|h| format!("Build {}{}\n{}", h.build, if h.version.is_empty() { String::new() } else { format!(" (v{})", h.version) }, h.notes.trim()))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[tauri::command]
async fn whats_new(app: State<'_, Shared>) -> Result<Option<WhatsNew>, String> {
    let current = selfupdate::build();
    if current == 0 {
        return Ok(None);
    }
    let (last, has_history) = {
        let st = app.state.lock().await;
        (st.last_seen_build, !st.installed.is_empty())
    };
    if last == current {
        return Ok(None);
    }
    // Existing user if: we recorded a previous build, or the self-updater
    // launched us, or they already have addons managed by AddonForge
    // (people on builds before this field existed). Otherwise fresh install.
    let just_updated = std::env::var("ADDONFORGE_JUST_UPDATED").is_ok();
    let existing = last != 0 || just_updated || has_history;
    let mut result = None;
    if existing {
        let url = std::env::var("ADDONFORGE_UPDATE_URL").ok();
        let r = selfupdate::check(&app.net, url.as_deref()).await;
        if let Some(l) = r.latest {
            if l.build == current {
                let notes = whats_new_text(&l, last, current);
                if !notes.trim().is_empty() {
                    result = Some(WhatsNew { version: l.version, build: l.build, notes });
                }
            }
        }
    }
    change_settings(&app, |st| st.last_seen_build = current).await?;
    Ok(result)
}

// ---------------------------------------------------------------- diagnostics

#[tauri::command]
async fn diagnostics(app: State<'_, Shared>) -> Result<String, String> {
    let st = app.state.lock().await.clone();
    let install = st.install_path.as_deref().and_then(|p| wow::describe_install(Path::new(p)));
    let pkgs = scan_packages(&app).await.unwrap_or_default();
    let mut s = String::new();
    s.push_str(&format!("AddonForge v{} build {}\n", selfupdate::version(), selfupdate::build()));
    s.push_str(&format!("OS: {} {}\n", std::env::consts::OS, std::env::consts::ARCH));
    s.push_str(&format!("Exe: {}\n", std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()));
    match &install {
        Some(i) => s.push_str(&format!("Install: {} ({}, {})\n", i.path, i.product, i.label)),
        None => s.push_str("Install: none selected\n"),
    }
    s.push_str(&format!(
        "CurseForge key: {} | pre-releases: {} | pinned: {} | ignored: {}\n",
        // Whose key it is, never the key.
        match sources::curseforge::key_origin() {
            sources::curseforge::KeyOrigin::User => "your own",
            sources::curseforge::KeyOrigin::Embedded => "built in",
            sources::curseforge::KeyOrigin::None => "none",
        },
        st.allow_prerelease,
        st.pinned.len(),
        st.ignored.len()
    ));
    s.push_str(&format!("Network: {}\n", st.network.summary()));
    s.push_str(&format!("Addons on disk: {}\n", pkgs.len()));
    for p in &pkgs {
        s.push_str(&format!(
            "  - {} [{}] {} {}{}\n",
            p.name,
            p.status,
            p.installed_version.clone().unwrap_or_default(),
            p.source_label,
            if p.managed { " (managed)" } else { "" }
        ));
    }
    s.push_str("\n--- log tail ---\n");
    s.push_str(&log::tail(40));
    Ok(redact_paths(&s))
}

/// Replace the user's home folder (and any `C:\Users\<name>` path) with a
/// placeholder, so a report can be shared without showing a Windows username.
fn redact_paths(text: &str) -> String {
    let mut out = text.to_string();
    if let Some(home) = dirs::home_dir() {
        let home = home.to_string_lossy().to_string();
        if !home.is_empty() {
            out = out.replace(&home, "~");
            out = out.replace(&home.replace('\\', "/"), "~");
        }
    }
    // Any remaining users folder, from either slash style.
    for marker in ["Users\\", "Users/"] {
        let mut result = String::new();
        let mut rest = out.as_str();
        while let Some(i) = rest.find(marker) {
            result.push_str(&rest[..i + marker.len()]);
            rest = &rest[i + marker.len()..];
            let name_end = rest.find(|c: char| c == '\\' || c == '/' || c.is_whitespace()).unwrap_or(rest.len());
            result.push_str("<user>");
            rest = &rest[name_end..];
        }
        result.push_str(rest);
        out = result;
    }
    out
}

// ---------------------------------------------------------------- boot

fn make_app() -> Shared {
    let st = AppState::load();
    // https only on every hop, a redirect limit, the CurseForge key kept on
    // CurseForge, and the user's network settings: all in `net.rs`.
    let net = net::Net::new(st.network.clone());
    if st.network.offline {
        logi!("offline mode is on: no network requests");
    }
    if let Some(p) = &st.install_path {
        install::clean_tmp(&addons_dir(p));
    }
    let stale = install::clean_downloads(&downloads_dir());
    if stale > 0 {
        logi!("removed {stale} abandoned download(s)");
    }
    let secrets = secrets::Secrets::os().map(Arc::new).map_err(|e| e.to_string());
    match &secrets {
        Ok(store) => match store.get(secrets::CURSEFORGE_KEY) {
            Ok(Some(key)) => sources::curseforge::set_user_key(Some(key)),
            Ok(None) => {}
            Err(e) => loge!("curseforge key: could not read it from {}: {e}", store.label()),
        },
        Err(e) => loge!("credential store unavailable: {e}"),
    }
    Arc::new(App {
        net,
        state: Mutex::new(st),
        catalog: Mutex::new(None),
        stats: Mutex::new(None),
        icon_cache: Mutex::new(HashMap::new()),
        secrets,
    })
}

/// Headless mode: prints JSON, returns a process exit code.
pub fn cli(args: &[String]) -> i32 {
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    let app = make_app();
    let out = |v: serde_json::Value| println!("{}", serde_json::to_string_pretty(&v).unwrap());
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    let res: Result<serde_json::Value, String> = rt.block_on(async {
        match cmd {
            "installs" => {
                let found = wow::find_installs();
                if app.state.lock().await.install_path.is_none() {
                    if let Some(f) = found.iter().find(|i| i.flavor == "forever") {
                        let path = f.path.clone();
                        change_settings(&app, |st| {
                            if st.install_path.is_none() {
                                st.install_path = Some(path.clone());
                            }
                        })
                        .await?;
                    }
                }
                let selected = app.state.lock().await.install_path.clone();
                Ok(serde_json::json!({ "installs": found, "selected": selected }))
            }
            "use" => {
                let p = args.get(1).ok_or("usage: use <product folder>")?;
                let info = wow::describe_install(Path::new(p)).ok_or("not a WoW product folder")?;
                let path = info.path.clone();
                change_settings(&app, |st| st.install_path = Some(path)).await?;
                Ok(serde_json::to_value(info).unwrap())
            }
            "scan" => Ok(serde_json::to_value(scan_packages(&app).await?).unwrap()),
            "check" => {
                refresh_fingerprints(&app).await;
                let mut pkgs = scan_packages(&app).await?;
                let cat = catalog_cached(&app).await;
                check_all(app.clone(), &mut pkgs, &cat).await;
                Ok(serde_json::to_value(pkgs).unwrap())
            }
            "fingerprints" => {
                // Diagnostics: every folder's CurseForge fingerprint and match.
                let install = current_install(&app).await?;
                let dir = addons_dir(&install);
                let addons = dir.clone();
                let all = tokio::task::spawn_blocking(move || {
                    wow::scan_addons(Path::new(&install)).into_iter()
                        .filter_map(|f| fingerprint::folder_fingerprint(&dir.join(&f.folder)).map(|fp| (f.folder, fp)))
                        .collect::<Vec<_>>()
                }).await.map_err(err)?;
                let n = sources::curseforge::match_fingerprints(&app.net, &addons, &all).await.map_err(err)?;
                let rows: Vec<_> = all.iter().map(|(f, fp)| {
                    let m = sources::curseforge::folder_match(&addons, f);
                    serde_json::json!({ "folder": f, "fingerprint": fp,
                        "mod_id": m.as_ref().map(|m| m.mod_id), "file": m.map(|m| m.file_name) })
                }).collect();
                Ok(serde_json::json!({ "matched": n, "folders": rows }))
            }
            "catalog" => {
                let cat = catalog_cached(&app).await;
                Ok(serde_json::to_value(cat).unwrap())
            }
            "resolve" => {
                let cat = catalog_cached(&app).await;
                let st = app.state.lock().await.clone();
                let want: Vec<&CatalogEntry> = if args.get(1).map(String::as_str) == Some("all") {
                    cat.addons.iter().collect()
                } else {
                    cat.addons.iter().filter(|e| args[1..].iter().any(|a| a == &e.id)).collect()
                };
                let sem = Arc::new(Semaphore::new(8));
                let mut set = tokio::task::JoinSet::new();
                for e in want {
                    let e = e.clone();
                    let app = app.clone();
                    let sem = sem.clone();
                    let st = st.clone();
                    set.spawn(async move {
                        let _p = sem.acquire().await;
                        let src = pick_source(Some(&e), &AddonFolder::default(), None);
                        let r = match &src {
                            Some(s) => sources::resolve(
                                &app.net,
                                s,
                                ResolveOpts {
                                    asset_hint: e.asset_hint.as_deref(),
                                                                prerelease: st.allow_prerelease,
                                },
                            )
                            .await
                            .map_err(|x| x.to_string()),
                            None => Err("link-only".into()),
                        };
                        serde_json::json!({
                            "id": e.id,
                            "source": src.map(|s| s.label()),
                            "ok": r.is_ok(),
                            "version": r.as_ref().ok().map(|r| r.version.clone()),
                            "forever": r.as_ref().ok().and_then(|r| r.forever),
                            "prerelease": r.as_ref().ok().map(|r| r.prerelease),
                            "file": r.as_ref().ok().map(|r| r.filename.clone()),
                            "error": r.err(),
                        })
                    });
                }
                let mut rows = Vec::new();
                while let Some(Ok(v)) = set.join_next().await {
                    rows.push(v);
                }
                rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                Ok(serde_json::Value::Array(rows))
            }
            "update" => {
                let key = args.get(1).ok_or("usage: update <package key>")?;
                let pkgs = scan_packages(&app).await?;
                let pkg = pkgs.into_iter().find(|p| &p.key == key).ok_or("no such package")?;
                let src = update_source(&pkg)?;
                let cat = catalog_cached(&app).await;
                let (hint, _) = entry_hint(&cat, &pkg);
                let force = args.iter().any(|a| a == "--force");
                if let Some(b) = auto_backup(&app).await {
                    logi!("automatic WTF backup: {b}");
                }
                let rec = install_from(&app, key, &src, hint.as_deref(), force).await?;
                Ok(serde_json::to_value(rec).unwrap())
            }
            "share" => {
                let mut data = export_data(&app).await?;
                for a in &mut data.addons {
                    a.version = None;
                    a.folders.clear();
                }
                let code = encode_share(&data)?;
                Ok(serde_json::json!({ "count": data.addons.len(), "link": code.clone(), "code": code }))
            }
            "share-open" => {
                let code = args.get(1).ok_or("usage: share-open <code>")?;
                let plan = import_plan(&app, decode_share(code)?).await?;
                Ok(serde_json::to_value(plan.into_iter().map(|r| serde_json::json!({
                    "name": r.name, "installed": r.installed, "installable": r.installable, "why": r.why,
                })).collect::<Vec<_>>()).unwrap())
            }
            "install" => {
                let id = args.get(1).ok_or("usage: install <catalog id>")?;
                let cat = catalog_cached(&app).await;
                let e = cat.addons.iter().find(|e| &e.id == id).cloned().ok_or("not in catalogue")?;
                let st = app.state.lock().await.clone();
                let src = pick_source(Some(&e), &AddonFolder::default(), None).ok_or("no source")?;
                let force = args.iter().any(|a| a == "--force");
                let key = key_for_source(&cat, &st, &src, None);
                let rec = install_from(&app, &key, &src, e.asset_hint.as_deref(), force).await?;
                Ok(serde_json::to_value(rec).unwrap())
            }
            "install-zip" => {
                let path = args.get(1).filter(|a| !a.starts_with("--")).ok_or("usage: install-zip <file.zip> [--force]")?;
                let force = args.iter().any(|a| a == "--force");
                let (key, rec) = install_local(&app, Path::new(path), force, None).await?;
                Ok(serde_json::json!({ "key": key, "installed": rec }))
            }
            "preview-zip" => {
                let path = args.get(1).ok_or("usage: preview-zip <file.zip>")?;
                Ok(serde_json::to_value(preview_local(&app, Path::new(path)).await?).unwrap())
            }
            "backup" => Ok(serde_json::to_value(do_backup(&app).await?).unwrap()),
            "search" => {
                let q = args[1..].join(" ");
                let mods = sources::curseforge::search(&app.net, &q, 15).await.map_err(|e| e.to_string())?;
                let st = app.state.lock().await.clone();
                Ok(serde_json::Value::Array(mods.iter().map(|m| serde_json::json!({
                    "id": m.id, "name": m.name, "downloads": m.download_count,
                    "distribution": m.allow_mod_distribution,
                    "pick": format!("{:?}", sources::curseforge::pick_file(m, st.allow_prerelease)),
                    "get": sources::curseforge::get_link(m, st.allow_prerelease),
                })).collect()))
            }
            "changelog" => {
                // Dry look at what the details window shows for a CurseForge project.
                let id: u64 = args.get(1).and_then(|s| s.parse().ok()).ok_or("usage: changelog <curseforge project id>")?;
                let prerelease = app.state.lock().await.allow_prerelease;
                let c = sources::curseforge::changelog(&app.net, id, prerelease).await.map_err(err)?;
                let d = c.map(curse_details).unwrap_or_default();
                Ok(serde_json::json!({ "summary": d.summary, "version": d.changelog_version, "changelog": d.changelog }))
            }
            "curse" => {
                let id: u64 = args.get(1).and_then(|s| s.parse().ok()).ok_or("usage: curse <project id> [--force]")?;
                let force = args.iter().any(|a| a == "--force");
                let src = Source::Curse(id);
                let cat = catalog_cached(&app).await;
                let st = app.state.lock().await.clone();
                let key = key_for_source(&cat, &st, &src, None);
                let rec = install_from(&app, &key, &src, None, force).await?;
                Ok(serde_json::to_value(rec).unwrap())
            }
            "curse-key" => match args.get(1).map(String::as_str) {
                Some("status") | None => Ok(serde_json::to_value(curse_key_state()).unwrap()),
                // The key is read from standard input, never from the command
                // line, so it stays out of shell history and the process list.
                Some("set") => {
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line).map_err(err)?;
                    Ok(serde_json::to_value(save_curse_key(&app, &line).await?).unwrap())
                }
                Some("clear") => Ok(serde_json::to_value(forget_curse_key(&app).await?).unwrap()),
                Some(_) => Err("usage: curse-key status | set (reads the key from standard input) | clear".into()),
            },
            "github" => {
                let repo = args.get(1).and_then(|r| sources::parse_github_repo(r)).ok_or("usage: github <owner/repo>")?;
                let force = args.iter().any(|a| a == "--force");
                let src = Source::Github(repo);
                let cat = catalog_cached(&app).await;
                let st = app.state.lock().await.clone();
                let key = key_for_source(&cat, &st, &src, None);
                let rec = install_from(&app, &key, &src, None, force).await?;
                Ok(serde_json::to_value(rec).unwrap())
            }
            "remove" => {
                let key = args.get(1).ok_or("usage: remove <package key>")?;
                let install = current_install(&app).await?;
                let pkg = scan_packages(&app).await?.into_iter().find(|p| &p.key == key).ok_or("no such package")?;
                let dir = addons_dir(&install);
                let lock = install::lock_addons(&dir).map_err(err)?;
                let gone = install::remove_folders_locked(&dir, &pkg.folders).map_err(err)?;
                let key_owned = key.clone();
                change_settings(&app, move |st| {
                    st.installed.remove(&key_owned);
                    st.pinned.remove(&key_owned);
                    st.ignored.remove(&key_owned);
                })
                .await?;
                drop(lock);
                Ok(serde_json::json!({ "removed": gone }))
            }
            "network" => {
                let mut policy = app.net.policy();
                if let Some(name) = args.get(1) {
                    let on = match args.get(2).map(String::as_str) {
                        Some("on") => true,
                        Some("off") => false,
                        _ => return Err(format!("usage: network [{} on|off]", net::Policy::SWITCHES.join("|"))),
                    };
                    if !policy.set(name, on) {
                        return Err(format!("no network switch called {name:?}; there are: {}", net::Policy::SWITCHES.join(", ")));
                    }
                    let saved = policy.clone();
                    change_settings(&app, move |st| st.network = saved).await?;
                }
                Ok(serde_json::to_value(policy).unwrap())
            }
            "prerelease" => {
                let v = args.get(1).map(|s| s == "on").unwrap_or(false);
                change_settings(&app, |st| st.allow_prerelease = v).await?;
                Ok(serde_json::json!({ "allow_prerelease": v }))
            }
            "pin" | "ignore" => {
                let key = args.get(1).ok_or("usage: pin|ignore <key> on|off")?.clone();
                let on = args.get(2).map(|s| s == "on").unwrap_or(true);
                change_settings(&app, |st| {
                    let set = if cmd == "pin" { &mut st.pinned } else { &mut st.ignored };
                    if on { set.insert(key.clone()); } else { set.remove(&key); }
                })
                .await?;
                Ok(serde_json::json!({ cmd: key, "on": on }))
            }
            "export" => {
                let path = args.get(1).ok_or("usage: export <file.json>")?;
                let data = export_data(&app).await?;
                std::fs::write(path, serde_json::to_vec_pretty(&data).map_err(err)?).map_err(err)?;
                Ok(serde_json::json!({ "exported": data.addons.len(), "path": path }))
            }
            "selfcheck" => {
                let url = args.get(1).cloned().or_else(|| std::env::var("ADDONFORGE_UPDATE_URL").ok());
                let r = selfupdate::check(&app.net, url.as_deref()).await;
                Ok(serde_json::to_value(r).unwrap())
            }
            #[cfg(not(windows))]
            "selfupdate" if !selfupdate::enabled() => Err(selfupdate::OFF.into()),
            #[cfg(not(windows))]
            "selfupdate" => Err(format!("self-update is Windows-only; get the new version from {}", selfupdate::RELEASES_URL)),
            #[cfg(windows)]
            "selfupdate" => {
                let url = args.get(1).cloned().or_else(|| std::env::var("ADDONFORGE_UPDATE_URL").ok());
                let r = selfupdate::check(&app.net, url.as_deref()).await;
                if !r.enabled {
                    return Err(selfupdate::OFF.into());
                }
                let latest = r.latest.ok_or("no update info")?;
                let force = args.iter().any(|a| a == "--force");
                if !r.available && !force {
                    return Err("already up to date (use --force to test)".into());
                }
                let p = selfupdate::apply(&app.net, &latest).await.map_err(err)?;
                Ok(serde_json::json!({ "started": p }))
            }
            "diag" => {
                let st = app.state.lock().await.clone();
                Ok(serde_json::json!({ "state": st, "log_tail": log::tail(20) }))
            }
            _ => Err("usage: addonforge --cli installs | use <dir> | scan | check | catalog | resolve <id..>|all | update <key> [--force] | install <catalog-id> [--force] | install-zip <file.zip> [--force] | github <owner/repo> [--force] | search <text> | curse <project id> [--force] | curse-key status|set|clear | prerelease on|off | pin|ignore <key> on|off | export <file> | selfcheck [url] | selfupdate [url] [--force] | diag".into()),
        }
    });
    match res {
        Ok(v) => {
            out(v);
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

pub fn run() {
    logi!("AddonForge v{} build {} starting", selfupdate::version(), selfupdate::build());
    let app = make_app();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(app)
        .invoke_handler(tauri::generate_handler![
            get_settings,
            find_installs,
            live_folder_hint,
            dismiss_live_hint,
            backup_wtf,
            open_backups_folder,
            set_install_path,
            set_prefs,
            set_pin,
            set_ignore,
            scan,
            check_updates,
            set_network,
            network_activity,
            update_package,
            catalog_list,
            catalog_curse_downloads,
            catalog_curse_links,
            bundles,
            curse_search,
            install_curse,
            set_curse_key,
            clear_curse_key,
            package_icons,
            catalog_icons,
            addon_details,
            install_catalog,
            install_source,
            install_github,
            preview_zip,
            install_zip,
            remove_package,
            open_addons_folder,
            open_log,
            export_list,
            share_code,
            import_code,
            import_list,
            check_self_update,
            skip_self_update,
            apply_self_update,
            whats_new,
            diagnostics,
            app_ready,
        ])
        .run(tauri::generate_context!())
        .expect("error while running AddonForge");
}

/// Called by the interface once it has finished starting. A copy that was just
/// updated counts as started only from this point, so a window that loads but
/// cannot run keeps the previous copy as a fallback.
#[tauri::command]
fn app_ready() {
    selfupdate::confirm_started();
}

pub fn note_replace(old: std::path::PathBuf, marker: Option<std::path::PathBuf>) {
    selfupdate::note_replace(old, marker);
}

#[cfg(test)]
mod tests {
    use sources::curseforge::FolderMatch;

    fn share_item(name: &str, source: Option<Source>) -> ExportItem {
        ExportItem { name: name.into(), key: format!("k:{name}"), source, version: None, folders: vec![] }
    }

    #[test]
    fn share_codes_round_trip_and_stay_short() {
        let addons: Vec<ExportItem> = (0..25)
            .map(|i| share_item(&format!("Addon number {i}"), Some(Source::Github(format!("SomeAuthor/addon-{i}")))))
            .chain([share_item("Details", Some(Source::Curse(61284))), share_item("Mine", None)])
            .collect();
        let file = ExportFile { addonforge: 1, flavor: "forever".into(), exported: 0, addons };
        let code = encode_share(&file).unwrap();
        assert!(code.starts_with("AF1:"));
        assert!(code.len() < 2000, "fits in one Discord message: {}", code.len());
        // Pasted with stray spaces, line breaks and Discord code backticks.
        let messy = format!("`  {}\n{} `", &code[..40], &code[40..]);
        let back = decode_share(&messy).unwrap();
        assert_eq!(back.addons.len(), 27);
        assert_eq!(back.addons[25].source, Some(Source::Curse(61284)));
        assert_eq!(back.addons[26].source, None);
        // A share link from another build's web page works too, with the colon escaped or not.
        let page = "https://example.github.io/AddonForge/share.html#";
        assert_eq!(decode_share(&format!("{page}{code}")).unwrap().addons.len(), 27);
        let escaped = format!("{page}AF1%3a{}", &code[4..]);
        assert_eq!(decode_share(&escaped).unwrap().addons.len(), 27);
        assert!(decode_share("https://example.com/#nothing").is_err());
    }

    #[test]
    fn bad_share_codes_are_refused() {
        assert!(decode_share("hello").is_err());
        assert!(decode_share("AF1:not base64 at all!!").is_err());
        assert!(decode_share("AF1:AAAA").is_err());
        assert!(decode_share(&format!("AF1:{}", "A".repeat(70_000))).is_err());
        // A tiny code that inflates past the limit (a "zip bomb") is refused.
        use base64::Engine;
        use std::io::Write;
        let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        z.write_all(&vec![b' '; 2 * 1024 * 1024]).unwrap();
        let bomb = format!("AF1:{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(z.finish().unwrap()));
        assert!(bomb.len() < SHARE_MAX_CHARS);
        assert_eq!(decode_share(&bomb).unwrap_err(), "That share code is too big");
    }

    #[test]
    fn only_the_oldest_automatic_backups_are_pruned() {
        let dir = std::env::temp_dir().join(format!("af-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for i in 0..7 {
            let f = dir.join(format!("WTF-forever-auto-2026112{i}-1200.zip"));
            std::fs::write(&f, "x").unwrap();
            std::fs::File::options().write(true).open(&f).unwrap()
                .set_modified(t0 + std::time::Duration::from_secs(i * 60)).unwrap();
        }
        std::fs::write(dir.join("WTF-forever-20261120-1200.zip"), "manual").unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        prune_auto_backups(&dir, 5);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left.len(), 7);
        assert!(left.contains(&"WTF-forever-20261120-1200.zip".to_string()));
        assert!(!left.contains(&"WTF-forever-auto-20261120-1200.zip".to_string()));
        assert!(!left.contains(&"WTF-forever-auto-20261121-1200.zip".to_string()));
        assert!(left.contains(&"WTF-forever-auto-20261126-1200.zip".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fingerprint_release_needs_every_folder_of_the_package_to_agree() {
        let folders = vec!["Node".to_string(), "Node_Data".to_string()];
        let m = |mod_id, file: &str| Some(FolderMatch { mod_id, file_name: file.into() });
        // Both folders from the same file: that file is what is installed.
        assert_eq!(release_from_matches(&folders, 7, |_| m(7, "Node-2.0")), Some("Node-2.0".into()));
        // An unchanged data module matches the new release while the main folder is
        // the old one: no answer, so the version check is not fooled into "current".
        assert_eq!(
            release_from_matches(&folders, 7, |f| m(7, if f == "Node" { "Node-1.9" } else { "Node-2.0" })),
            None
        );
        // One folder unmatched, or matched to another project: no answer either.
        assert_eq!(release_from_matches(&folders, 7, |f| if f == "Node" { m(7, "Node-2.0") } else { None }), None);
        assert_eq!(release_from_matches(&folders, 7, |f| m(if f == "Node" { 7 } else { 8 }, "Node-2.0")), None);
        assert_eq!(release_from_matches(&[], 7, |_| m(7, "Node-2.0")), None);
    }

    #[test]
    fn a_curseforge_questiedb_is_its_own_package_and_questie_follows_it() {
        let cat = Catalog {
            addons: vec![CatalogEntry {
                id: "questie".into(), name: "Questie".into(), github: Some("Questie/Questie".into()),
                curse: Some(334372), folders: vec!["Questie".into(), "QuestieDB".into()],
                group_required_dependencies: true, ..Default::default()
            }],
            ..Default::default()
        };
        let questie = AddonFolder { folder: "Questie".into(), title: "Questie".into(), version: Some("12.7.0".into()),
            dependencies: vec!["QuestieDB".into()], ..Default::default() };
        let db = |curse| AddonFolder { folder: "QuestieDB".into(), title: "QuestieDB".into(), version: Some("1.0.14".into()), curse, ..Default::default() };
        // GitHub bundle (no CurseForge match for the database): one package, as before.
        let pkgs = build_packages(&AppState::default(), &cat, &[questie.clone(), db(None)]);
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].source, Some(Source::Github("Questie/Questie".into())));
        // From the CurseForge app: two packages.
        let pkgs = build_packages(&AppState::default(), &cat, &[questie.clone(), db(Some(555))]);
        assert_eq!(pkgs.len(), 2);
        let q = pkgs.iter().find(|p| p.key == "cat:questie").unwrap();
        let d = pkgs.iter().find(|p| p.key == "curse:555").unwrap();
        assert_eq!(q.folders, vec!["Questie".to_string()]);
        assert_eq!(d.folders, vec!["QuestieDB".to_string()]);
        if sources::curseforge::available() {
            assert_eq!(q.source, Some(Source::Curse(334372)));
            assert_eq!(d.source, Some(Source::Curse(555)));
        }
        // Installed by us as the bundle: stays one package whatever the id says.
        let mut st = AppState::default();
        st.installed.insert("cat:questie".into(), Installed {
            source: "github".into(), source_id: "Questie/Questie".into(), version: "x".into(),
            folders: vec!["Questie".into(), "QuestieDB".into()], ..Default::default()
        });
        assert_eq!(build_packages(&st, &cat, &[questie, db(Some(555))]).len(), 1);
    }

    #[test]
    fn fingerprint_match_gives_an_unknown_folder_its_curseforge_source() {
        // Issue #8: a CurseForge-app install with no TOC ids and no catalogue entry.
        let mut folders = vec![
            AddonFolder { folder: "NodeSight".into(), title: "Node Sight".into(), version: Some("2.0.4".into()), ..Default::default() },
            AddonFolder { folder: "NodeSight_Data".into(), title: "Node Sight Data".into(), dependencies: vec!["NodeSight".into()], ..Default::default() },
            // Wago-only TOC (Wago is no longer a source): CurseForge takes over.
            AddonFolder { folder: "AHledger".into(), title: "AHledger".into(), wago: Some("abc".into()), ..Default::default() },
            // A folder with its own id keeps it.
            AddonFolder { folder: "Tagged".into(), title: "Tagged".into(), curse: Some(7), ..Default::default() },
            AddonFolder { folder: "Mine".into(), title: "Mine".into(), ..Default::default() },
        ];
        let hit = |mod_id| Some(FolderMatch { mod_id, file_name: "x".into() });
        apply_matches(&mut folders, |f| match f {
            "NodeSight" | "NodeSight_Data" => hit(100),
            "AHledger" => hit(200),
            "Tagged" => hit(999),
            _ => None,
        });
        assert_eq!(folders[3].curse, Some(7));
        assert_eq!(folders[4].curse, None);
        let pkgs = build_packages(&AppState::default(), &Catalog::default(), &folders);
        let node = pkgs.iter().find(|p| p.folders.iter().any(|f| f == "NodeSight")).unwrap();
        assert_eq!(node.folders.len(), 2, "both modules of one project form one package");
        let ah = pkgs.iter().find(|p| p.name == "AHledger").unwrap();
        let mine = pkgs.iter().find(|p| p.name == "Mine").unwrap();
        if sources::curseforge::available() {
            assert_eq!(node.source, Some(Source::Curse(100)));
            assert_eq!(ah.source, Some(Source::Curse(200)));
        }
        assert_eq!(mine.source, None);
    }

    #[test]
    fn live_folder_beats_beta_folder() {
        // Forward slashes: a separator on every platform CI runs on.
        let mk = |p: &str| WowInstall { path: p.into(), product: "x".into(), flavor: "forever".into(), label: "WoW: Forever".into() };
        let both = vec![mk("wow/_classic_beta_"), mk("wow/_forever_")];
        assert_eq!(preferred_forever(&both).unwrap().path, "wow/_forever_");
        let beta_only = vec![mk("wow/_classic_beta_")];
        assert_eq!(preferred_forever(&beta_only).unwrap().path, "wow/_classic_beta_");
        assert!(preferred_forever(&[]).is_none());
        assert_eq!(folder_name("wow/_Forever_"), "_forever_");
    }

    #[test]
    fn whats_new_joins_skipped_builds() {
        use selfupdate::{HistoryNote, Latest};
        let h = |b: u32, n: &str| HistoryNote { version: "0.4.0".into(), build: b, notes: n.into() };
        let l = Latest { version: "0.4.0".into(), build: 22, notes: "twenty-two".into(), history: vec![h(22, "twenty-two"), h(21, "twenty-one"), h(20, "twenty"), h(19, "nineteen")], ..Default::default() };
        let t = whats_new_text(&l, 19, 22);
        assert!(t.starts_with("Build 20 (v0.4.0)\ntwenty"), "{t}");
        assert!(t.contains("Build 21") && t.ends_with("twenty-two"));
        assert!(!t.contains("nineteen"));
        assert_eq!(whats_new_text(&l, 21, 22), "twenty-two");
        assert_eq!(whats_new_text(&l, 0, 22), "twenty-two", "no record of a previous build: just this one");
        let bare = Latest { build: 22, notes: "only".into(), ..Default::default() };
        assert_eq!(whats_new_text(&bare, 19, 22), "only");
    }

    #[test]
    fn stamp_is_sortable_and_sane() {
        let s = chrono_stamp();
        assert_eq!(s.len(), 13, "{s}");
        assert!(s.starts_with("20"), "{s}");
        assert_eq!(&s[8..9], "-");
    }

    #[test]
    fn a_curseforge_release_name_is_only_an_update_when_it_plainly_is() {
        assert_eq!(version_numbers("Bartender4-4.16.0"), Some(vec![4, 16, 0]), "the 4 in the name is not a version");
        assert_eq!(version_numbers("Details!-v12.1.2"), Some(vec![12, 1, 2]));
        assert_eq!(version_numbers("Leatrix_Plus_Forever_1.60.01.zip"), Some(vec![1, 60, 1]));
        assert_eq!(version_numbers("12.1.2 (release)"), Some(vec![12, 1, 2]));
        assert_eq!(version_numbers("HealBot"), None);

        assert!(later_version("4.15.3", "Bartender4-4.16.0"));
        assert!(later_version("1.2", "1.2.1"));
        assert!(!later_version("4.16.0", "Bartender4-4.16.0"), "same version");
        assert!(!later_version("4.16.1", "Bartender4-4.16.0"), "older on CurseForge");
        assert!(!later_version("1.2.0", "1.2"), "a shorter name is not an update");
        // Nothing readable as a version never claims an update.
        assert!(!later_version("latest", "Bartender4-4.16.0"));
        assert!(!later_version("4.15.3", "nightly build"));
    }

    #[test]
    fn a_curseforge_only_row_says_when_a_key_would_fix_it() {
        // No key and the author allows third-party downloads: the user can fix it.
        assert!(curse_only_note(false, false).contains("add your CurseForge API key"));
        // The author opted out, or there is a key and still no source: a key changes nothing.
        for (opted_out, have_key) in [(true, false), (true, true), (false, true)] {
            assert!(!curse_only_note(opted_out, have_key).contains("API key"), "{opted_out} {have_key}");
        }
        // An opted-out row says whose choice it was, key or no key.
        for have_key in [false, true] {
            assert!(curse_only_note(true, have_key).starts_with("Its author lets only CurseForge's own app"), "{have_key}");
        }
    }

    #[test]
    fn an_opted_out_install_explains_itself_without_the_internal_tag() {
        let opted_out = anyhow::anyhow!("{}: the author only distributes this addon through CurseForge's own app", sources::curseforge::OPT_OUT);
        let msg = resolve_error(&opted_out);
        assert!(!msg.contains(sources::curseforge::OPT_OUT), "{msg}");
        assert!(msg.contains("Its author lets only CurseForge's own app download it"), "{msg}");
        assert!(!msg.contains("API key"), "a key would not help: {msg}");
        // Anything else passes through as it was.
        let other = anyhow::anyhow!("CurseForge has no Forever release for this addon");
        assert_eq!(resolve_error(&other), "CurseForge has no Forever release for this addon");
    }

    #[test]
    fn a_curseforge_search_row_says_why_it_is_link_only() {
        use sources::curseforge::Pick;
        let ready = Remote {
            version: "1.0".into(),
            download_url: "https://edge.forgecdn.net/files/1/2/a.zip".into(),
            filename: "a.zip".into(),
            forever: Some(true),
            prerelease: false,
            hash: None,
        };
        assert_eq!(curse_link_reason(&Pick::Ready(ready)), None);
        assert_eq!(curse_link_reason(&Pick::NeedsFile(7)), None);
        assert_eq!(curse_link_reason(&Pick::OptOut), Some("author"));
        assert_eq!(curse_link_reason(&Pick::NoForeverFile), Some("no-forever"));
    }

    #[test]
    fn settings_on_disk_have_no_place_for_an_api_key() {
        // The CurseForge key lives in the OS credential store. If a field for it
        // ever appears in the settings file, this fails.
        let mut value = serde_json::to_value(AppState::default()).unwrap();
        // The network switches are named after the sites (one is "curseforge"),
        // and are on/off flags only.
        let network = value.as_object_mut().unwrap().remove("network").unwrap();
        assert!(network.as_object().unwrap().values().all(|v| v.is_boolean()), "{network}");
        let json = value.to_string().to_ascii_lowercase();
        assert!(!json.contains("curse"), "{json}");
        let fields: Vec<&str> = json.split('"').filter(|part| part.contains("key")).collect();
        assert!(fields.is_empty(), "no field for a key of any kind: {fields:?}");
    }

    #[test]
    fn chosen_source_respects_what_the_entry_offers() {
        let mut e = CatalogEntry {
            name: "Thing".into(),
            github: Some("a/b".into()),
            curse: Some(5),
            wago: Some("w".into()),
            ..Default::default()
        };
        assert!(matches!(chosen_source(&e, "github"), Ok(Source::Github(r)) if r == "a/b"));
        assert!(chosen_source(&e, "wago").is_err(), "Wago is not a source any more");
        assert!(chosen_source(&e, "wowi").is_err(), "not listed");
        assert!(chosen_source(&e, "bogus").is_err());
        e.curse_locked = true;
        assert!(chosen_source(&e, "curse").is_err(), "opted-out authors stay link only");
    }

    use super::*;

    fn folder(name: &str, deps: &[&str], part_of: Option<&str>) -> AddonFolder {
        AddonFolder {
            folder: name.into(),
            title: name.into(),
            version: Some("1.0".into()),
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            part_of: part_of.map(|s| s.to_string()),
            interfaces: vec![16001],
            forever_interface: true,
            ..Default::default()
        }
    }

    #[test]
    fn installed_retail_addons_are_flagged_on_forever_but_classic_era_ones_are_not() {
        let with = |name: &str, nums: &[u32]| AddonFolder {
            interfaces: nums.to_vec(),
            forever_interface: nums.iter().any(|n| wow::FOREVER_INTERFACE_RANGE.contains(n)),
            ..folder(name, &[], None)
        };
        let folders = vec![
            with("Leatrix_Plus", &[120007]),
            with("OldClassic", &[11507]),
            with("Questie", &[16001, 11507]),
            with("NoNumbers", &[]),
            with("MopThing", &[50500, 120007]),
        ];
        let mut pkgs = build_packages(&AppState::default(), &Catalog::default(), &folders);
        mark_wrong_edition(&mut pkgs, &folders, "forever", Some(16001));
        let flag = |n: &str| pkgs.iter().find(|p| p.name == n).unwrap().wrong_edition.clone();
        assert_eq!(flag("Leatrix_Plus").as_deref(), Some("Retail 12.0.7"));
        assert_eq!(flag("MopThing").as_deref(), Some("Mists Classic 5.5.0, Retail 12.0.7"));
        assert_eq!(flag("OldClassic"), None, "Classic Era addons load as out of date on Forever");
        assert_eq!(flag("Questie"), None);
        assert_eq!(flag("NoNumbers"), None, "can't tell, so no flag");

        // Another game: compared by the client's own number.
        let mut pkgs = build_packages(&AppState::default(), &Catalog::default(), &folders);
        mark_wrong_edition(&mut pkgs, &folders, "retail", Some(120007));
        assert_eq!(pkgs.iter().find(|p| p.name == "Leatrix_Plus").unwrap().wrong_edition, None);
        assert!(pkgs.iter().find(|p| p.name == "OldClassic").unwrap().wrong_edition.is_some());
    }

    fn grouped_folder(name: &str, deps: &[&str], group: &str) -> AddonFolder {
        AddonFolder { group: Some(group.into()), ..folder(name, deps, None) }
    }

    fn dependency_catalog() -> Catalog {
        serde_json::from_str(r#"{"addons":[{
            "id":"atlas","name":"Atlas suite","github":"author/Atlas","folders":["Atlas"],
            "group_required_dependencies":true
        }]}"#).unwrap()
    }

    fn dependency_folders() -> Vec<AddonFolder> {
        let mut client = folder("Atlas", &["AtlasData"], None);
        client.version = Some("2.4".into());
        client.author = Some("Client author".into());
        let mut data = folder("AtlasData", &[], None);
        data.version = Some("7.1".into());
        data.author = Some("Data author".into());
        vec![client, data]
    }

    fn remote(version: &str) -> Remote {
        Remote {
            version: version.into(),
            download_url: "https://example.test/Atlas.zip".into(), filename: "Atlas.zip".into(),
            forever: Some(true), prerelease: false, hash: None,
        }
    }


    #[test]
    fn source_installs_use_catalogue_identity_when_known() {
        let catalog = dependency_catalog();
        let mut state = AppState::default();
        let source = Source::Github("AUTHOR/aTlAs".into());
        assert_eq!(key_for_source(&catalog, &state, &source, None), "cat:atlas");
        assert_eq!(key_for_source(&catalog, &state, &source, Some("github:author/Atlas")), "cat:atlas");
        assert_eq!(key_for_source(&catalog, &state, &Source::Github("other/Atlas".into()), None), "github:other/Atlas");
        assert_eq!(key_for_source(&catalog, &state, &Source::Github("other/Atlas".into()), Some("custom:Atlas")), "custom:Atlas");
        assert_eq!(key_for_source(&catalog, &state, &Source::Wowi(123), None), "wowi:123");
        // A list can't install another repo under a catalogue addon's identity.
        assert_eq!(key_for_source(&catalog, &state, &Source::Github("other/Atlas".into()), Some("cat:atlas")), "github:other/Atlas");
        assert_eq!(key_for_source(&catalog, &state, &source, Some("cat:atlas")), "cat:atlas");

        let recorded = Installed {
            source: "github".into(), source_id: "Author/ATLAS".into(),
            folders: vec!["Atlas".into()], ..Default::default()
        };
        state.installed.insert("github:author/Atlas".into(), recorded.clone());
        assert_eq!(key_for_source(&catalog, &state, &source, None), "github:author/Atlas");
        state.installed.insert("cat:atlas".into(), recorded.clone());
        assert_eq!(key_for_source(&catalog, &state, &source, None), "cat:atlas");
        assert_eq!(key_for_source(&catalog, &state, &source, Some("github:author/Atlas")), "github:author/Atlas");
        state.installed.insert("folder:Atlas".into(), recorded);
        assert_eq!(key_for_source(&catalog, &state, &source, Some("folder:Atlas")), "folder:Atlas");
    }

    #[test]
    fn catalogue_opt_in_groups_required_dependencies_under_the_primary() {
        let mut folders = dependency_folders();
        folders.reverse();
        folders[1].dependencies = vec!["ATLASDATA".into()];
        let packages = build_packages(&AppState::default(), &dependency_catalog(), &folders);
        assert_eq!(packages.len(), 1);
        let package = &packages[0];
        assert_eq!(package.key, "cat:atlas");
        assert_eq!(package.name, "Atlas suite");
        assert_eq!(package.author.as_deref(), Some("Client author"));
        assert_eq!(package.installed_version.as_deref(), Some("2.4"));
        assert_eq!(package.source, Some(Source::Github("author/Atlas".into())));
        assert_eq!(package.folders, vec!["Atlas", "AtlasData"]);
        assert_eq!(installed_catalog_ids(packages), vec!["atlas"]);
    }

    #[test]
    fn required_dependency_grouping_is_disabled_by_default() {
        let catalog: Catalog = serde_json::from_str(r#"{"addons":[{
            "id":"atlas","name":"Atlas","folders":["Atlas"]
        }]}"#).unwrap();
        assert!(!catalog.addons[0].group_required_dependencies);
        let packages = build_packages(&AppState::default(), &catalog, &dependency_folders());
        assert_eq!(packages.len(), 2);
        assert_eq!(packages.iter().find(|p| p.key == "cat:atlas").unwrap().folders, vec!["Atlas"]);
    }

    #[test]
    fn opt_in_groups_only_direct_non_blizzard_dependencies() {
        let mut folders = dependency_folders();
        folders[0].dependencies.extend(["Blizzard_Shared".into(), "MissingData".into()]);
        folders[1].dependencies.push("SharedStorage".into());
        for name in ["Blizzard_Shared", "OptionalAddon", "SharedStorage"] {
            folders.push(folder(name, &[], None));
        }
        folders.push(folder("IndependentTool", &["AtlasData"], None));
        let packages = build_packages(&AppState::default(), &dependency_catalog(), &folders);
        assert_eq!(packages.len(), 5);
        let bundle = packages.iter().find(|p| p.key == "cat:atlas").unwrap();
        assert_eq!(bundle.folders, vec!["Atlas", "AtlasData"]);
        assert_eq!(bundle.missing_deps.len(), 1);
        assert_eq!(bundle.missing_deps[0].folder, "MissingData");
        assert_eq!(packages.iter().find(|p| p.key == "folder:IndependentTool").unwrap().folders, vec!["IndependentTool"]);
    }

    #[test]
    fn managed_package_keys_preserve_catalogue_membership() {
        for owner in ["cat:atlas", "github:author/Atlas", "folder:Atlas"] {
            let mut state = AppState::default();
            state.installed.insert(owner.into(), Installed {
                source: "github".into(), source_id: "author/Atlas".into(),
                folders: vec!["Atlas".into()], version: "recorded-release".into(), ..Default::default()
            });
            let packages = build_packages(&state, &dependency_catalog(), &dependency_folders());
            assert_eq!(packages.len(), 1);
            assert_eq!(packages[0].key, owner);
            assert_eq!(packages[0].folders, vec!["Atlas", "AtlasData"]);
            assert_eq!(packages[0].installed_version.as_deref(), Some("recorded-release"));
            let installed_ids = installed_catalog_ids(packages);
            assert_eq!(installed_ids, vec!["atlas"]);
        }
    }

    #[test]
    fn dependency_modules_use_existing_grouping() {
        let mut folders = dependency_folders();
        folders.push(grouped_folder("AtlasOptions", &["Atlas"], "Atlas"));
        folders.push(grouped_folder("AtlasDataOptions", &["AtlasData"], "AtlasData"));
        folders.push(grouped_folder("AtlasDataLayout", &["AtlasDataOptions"], "AtlasDataOptions"));
        folders.reverse();
        let packages = build_packages(&AppState::default(), &dependency_catalog(), &folders);
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].folders, vec!["Atlas", "AtlasData", "AtlasDataLayout", "AtlasDataOptions", "AtlasOptions"]);
        assert_eq!(packages[0].installed_version.as_deref(), Some("2.4"));
    }

    #[test]
    fn required_dependency_grouping_preserves_existing_module_ownership() {
        for owner in ["catalogue", "managed", "standalone"] {
            for hint in ["part_of", "group", "stem"] {
                let mut catalog = dependency_catalog();
                let mut state = AppState::default();
                let expected_key = match owner {
                    "catalogue" => {
                        catalog.addons.push(serde_json::from_str(r#"{
                            "id":"other","name":"Other addon","folders":["OtherRoot"]
                        }"#).unwrap());
                        "cat:other"
                    }
                    "managed" => {
                        state.installed.insert("github:provider/Other".into(), Installed {
                            source: "github".into(), source_id: "provider/Other".into(),
                            folders: vec!["OtherRoot".into()], ..Default::default()
                        });
                        "github:provider/Other"
                    }
                    _ => "folder:OtherRoot",
                };
                let module_name = if hint == "stem" { "OtherRoot_Data" } else { "SharedData" };
                let options_name = format!("{module_name}Options");
                let mut module = folder(module_name, &["OtherRoot"], None);
                match hint {
                    "part_of" => module.part_of = Some("OtherRoot".into()),
                    "group" => module.group = Some("OtherRoot".into()),
                    _ => {}
                }
                let folders = vec![
                    folder("Atlas", &[module_name], None),
                    module,
                    grouped_folder(&options_name, &[module_name], module_name),
                    folder("OtherRoot", &[], None),
                ];
                let packages = build_packages(&state, &catalog, &folders);
                assert_eq!(packages.len(), 2, "{owner}: {hint}");
                let bundle = packages.iter().find(|p| p.key == "cat:atlas").unwrap();
                assert_eq!(bundle.folders, vec!["Atlas"], "{owner}: {hint}");
                let other = packages.iter().find(|p| p.key == expected_key).unwrap();
                assert_eq!(other.folders, vec!["OtherRoot".to_string(), module_name.into(), options_name]);
                let protected = protected_package_folders(&state, &packages, &bundle.key);
                assert_eq!(protected.get(&module_name.to_ascii_lowercase()).map(String::as_str), Some(expected_key));
            }
        }
    }

    #[test]
    fn dependency_alone_does_not_identify_a_bundle() {
        let mut catalog = dependency_catalog();
        let mut folders = dependency_folders()[1..].to_vec();
        let packages = build_packages(&AppState::default(), &catalog, &folders);
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].key, "folder:AtlasData");
        assert_eq!(packages[0].name, "AtlasData");
        assert_eq!(packages[0].installed_version.as_deref(), Some("7.1"));
        assert!(packages[0].catalog_id.is_none());
        assert!(packages[0].source.is_none());
        assert!(installed_catalog_ids(packages).is_empty());

        // Another identity folder cannot activate grouping without the primary.
        catalog.addons[0].folders.push("AtlasOptions".into());
        folders.push(folder("AtlasOptions", &["AtlasData"], None));
        let packages = build_packages(&AppState::default(), &catalog, &folders);
        assert_eq!(packages.len(), 2);
        assert_eq!(packages.iter().find(|p| p.key == "folder:AtlasData").unwrap().folders, vec!["AtlasData"]);
    }

    #[test]
    fn identified_dependencies_remain_independent() {
        for catalogued in [false, true] {
            let mut catalog = dependency_catalog();
            let mut folders = dependency_folders();
            let expected = if catalogued {
                catalog.addons.push(serde_json::from_str(r#"{
                    "id":"atlas-data","name":"Atlas Data","folders":["AtlasData"]
                }"#).unwrap());
                "cat:atlas-data"
            } else {
                folders[1].wago = Some("data-project".into());
                "wago:data-project"
            };
            let packages = build_packages(&AppState::default(), &catalog, &folders);
            assert_eq!(packages.len(), 2);
            assert_eq!(packages.iter().find(|p| p.key == "cat:atlas").unwrap().folders, vec!["Atlas"]);
            assert_eq!(packages.iter().find(|p| p.key == expected).unwrap().folders, vec!["AtlasData"]);
        }
    }

    #[test]
    fn ambiguous_required_dependencies_stay_independent() {
        let mut catalog = dependency_catalog();
        catalog.addons.push(serde_json::from_str(r#"{
            "id":"survey","name":"Survey","folders":["Survey"],"group_required_dependencies":true
        }"#).unwrap());
        let mut folders = dependency_folders();
        folders.push(folder("Survey", &["AtlasData"], None));
        for _ in 0..2 {
            let packages = build_packages(&AppState::default(), &catalog, &folders);
            assert_eq!(packages.len(), 3);
            assert_eq!(packages.iter().find(|p| p.key == "folder:AtlasData").unwrap().folders, vec!["AtlasData"]);
            catalog.addons.reverse();
        }
    }

    #[test]
    fn grouped_packages_use_recorded_provider_versions_for_updates() {
        // A package recorded as installed from Wago keeps its recorded version
        // but is checked against the catalogue's GitHub source now (build 25).
        for (kind, id, installed, available, expect_kind, expect_id) in [
            ("github", "author/Atlas", "Atlas-v2.4+v7.1", "Atlas-v2.4+v7.2", "github", "author/Atlas"),
            ("wago", "atlas-project", "v2.4+v7.1", "v2.4+v7.2", "github", "author/Atlas"),
        ] {
            let mut state = AppState::default();
            state.installed.insert("cat:atlas".into(), Installed {
                source: kind.into(), source_id: id.into(), version: installed.into(),
                folders: vec!["Atlas".into(), "AtlasData".into()], ..Default::default()
            });
            let package = build_packages(&state, &dependency_catalog(), &dependency_folders()).pop().unwrap();
            assert_eq!(package.installed_version.as_deref(), Some(installed));
            assert_eq!(package.source, Source::from_parts(expect_kind, expect_id));
            for (version, update) in [(installed, false), (available, true)] {
                let mut checked = package.clone();
                apply_remote(&mut checked, remote(version), None);
                assert_eq!(checked.update_available, update, "{kind}: {version}");
                assert_eq!(checked.status, if update { "update" } else { "ok" });
                assert_eq!(checked.remote_version.as_deref(), Some(version));
            }
        }
    }

    #[test]
    fn questie_bundle_checks_both_manual_versions_and_preserves_ownership() {
        let catalog = catalog::bundled();
        let mut questie = folder("Questie", &[], None);
        questie.version = Some("12.6.0".into());
        let mut database = folder("QuestieDB", &[], None);
        database.version = Some("1.0.10".into());
        let mut state = AppState::default();
        let folders = [database, questie];

        let packages = build_packages(&state, &catalog, &folders);
        assert_eq!(packages.len(), 1);
        let mut package = packages.into_iter().next().unwrap();
        assert_eq!(package.key, "cat:questie");
        assert_eq!(package.folders, ["Questie", "QuestieDB"]);
        assert_eq!(package.installed_version.as_deref(), Some("12.6.0"));
        apply_remote(&mut package, remote("Questie-v12.6.0+v1.0.10"), None);
        assert_eq!(package.status, "ok");
        apply_remote(&mut package, remote("Questie-v12.6.0+v1.0.11"), None);
        assert_eq!(package.status, "update");

        let packages = build_packages(&state, &catalog, &folders[..1]);
        assert_eq!(packages[0].key, "folder:QuestieDB");

        let legacy_key = "github:questie/questie";
        state.installed.insert(legacy_key.into(), Installed {
            source: "github".into(), source_id: "Questie/Questie".into(),
            version: "Questie-v12.6.0+v1.0.10".into(),
            folders: vec!["Questie".into()], ..Default::default()
        });
        let packages = build_packages(&state, &catalog, &folders);
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].key, legacy_key);
        assert!(!protected_package_folders(&state, &packages, legacy_key).contains_key("questiedb"));

        let db_key = "github:questie/questiedb";
        state.installed.insert(db_key.into(), Installed {
            source: "github".into(), source_id: "Questie/QuestieDB".into(),
            folders: vec!["QuestieDB".into()], ..Default::default()
        });
        let packages = build_packages(&state, &catalog, &folders);
        assert_eq!(packages.len(), 2);
        assert_eq!(packages.iter().find(|p| p.key == db_key).unwrap().name, "QuestieDB");
        let protected = protected_package_folders(&state, &packages, legacy_key);
        assert_eq!(protected.get("questiedb").map(String::as_str), Some(db_key));
    }

    #[test]
    fn independently_managed_dependencies_keep_their_source_version_and_folders() {
        for owner in ["github:provider/AtlasData", "folder:AtlasData"] {
            let mut state = AppState::default();
            state.installed.insert(owner.into(), Installed {
                source: "github".into(), source_id: "provider/AtlasData".into(),
                version: "provider-8".into(), folders: vec!["AtlasData".into()],
                ..Default::default()
            });
            let mut folders = dependency_folders();
            folders[1].group = Some("Atlas".into());
            folders[1].dependencies = vec!["Atlas".into()];
            folders.push(grouped_folder("AtlasDataOptions", &["AtlasData"], "AtlasData"));
            let packages = build_packages(&state, &dependency_catalog(), &folders);
            assert_eq!(packages.len(), 2, "{owner}");
            let bundle = packages.iter().find(|p| p.key == "cat:atlas").unwrap();
            assert_eq!(bundle.folders, vec!["Atlas"]);
            let provider = packages.iter().find(|p| p.key == owner).unwrap();
            assert_eq!(provider.folders, vec!["AtlasData", "AtlasDataOptions"]);
            assert_eq!(provider.installed_version.as_deref(), Some("provider-8"));
            assert_eq!(provider.source, Some(Source::Github("provider/AtlasData".into())));
            assert!(provider.managed);
            let protected = protected_package_folders(&state, &packages, &bundle.key);
            assert_eq!(protected.get("atlasdata").map(String::as_str), Some(owner));
            assert!(!protected.contains_key("atlas"));
        }
    }

    #[test]
    fn installing_missing_dependencies_transfers_ownership_and_allows_later_updates() {
        use std::fs;
        use std::io::Write;

        let root = std::env::temp_dir().join(format!("af-transfer-{}-{}", std::process::id(), state::now_secs()));
        let addons = root.join("Interface").join("AddOns");
        fs::create_dir_all(addons.join("OtherData")).unwrap();
        fs::write(addons.join("OtherData").join("OtherData.toc"), "## Version: 7.1\n").unwrap();
        fs::write(addons.join("OtherData").join("keep.lua"), "keep other data").unwrap();
        let partial_owner = "github:provider/AtlasData";
        let stale_owner = "folder:AtlasLayout";
        let mut state = AppState::default();
        state.installed.insert(partial_owner.into(), Installed {
            source: "github".into(), source_id: "provider/AtlasData".into(),
            version: "provider-7.1".into(), folders: vec!["AtlasData".into(), "OtherData".into()],
            installed_at: 11,
        });
        state.installed.insert(stale_owner.into(), Installed {
            folders: vec!["aTlAsLaYoUt".into()], ..Default::default()
        });
        state.installed.insert("folder:Absent".into(), Installed {
            folders: vec!["Absent".into()], ..Default::default()
        });
        state.pinned.insert(stale_owner.into());
        state.pinned.insert(partial_owner.into());
        state.ignored.insert(stale_owner.into());
        state.ignored.insert("folder:Absent".into());
        let pinned = state.pinned.clone();
        let ignored = state.ignored.clone();
        let catalog = dependency_catalog();

        for (release, data_version) in [("Atlas-v2.4+v7.1", "7.1"), ("Atlas-v2.4+v7.2", "7.2")] {
            let packages = build_packages(&state, &catalog, &wow::scan_addons(&root));
            let protected = protected_package_folders(&state, &packages, "cat:atlas");
            let zip_path = root.join("release.zip");
            let mut archive = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
            for (name, contents) in [
                ("Atlas/Atlas.toc", "## Version: 2.4\n## RequiredDeps: AtlasData, AtlasLayout\n".into()),
                ("AtlasData/AtlasData.toc", format!("## Version: {data_version}\n")),
                ("AtlasData/data.lua", format!("database {data_version}")),
                ("AtlasLayout/AtlasLayout.toc", "## Version: 1\n".into()),
            ] {
                archive.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                archive.write_all(contents.as_bytes()).unwrap();
            }
            archive.finish().unwrap();
            let mut folders = install::place(&zip_path, &addons, &protected).unwrap().folders;
            folders.sort();
            assert_eq!(folders, vec!["Atlas", "AtlasData", "AtlasLayout"]);
            assert_eq!(fs::read_to_string(addons.join("AtlasData").join("data.lua")).unwrap(), format!("database {data_version}"));
            let installed = Installed {
                source: "github".into(), source_id: "author/Atlas".into(),
                version: release.into(), folders, installed_at: 22,
            };
            record_install(&mut state, "cat:atlas", &installed);

            let remaining = &state.installed[partial_owner];
            assert_eq!(remaining.folders, vec!["OtherData"]);
            assert_eq!(remaining.source, "github");
            assert_eq!(remaining.source_id, "provider/AtlasData");
            assert_eq!(remaining.version, "provider-7.1");
            assert_eq!(remaining.installed_at, 11);
            assert!(!state.installed.contains_key(stale_owner));
            assert_eq!(state.installed["folder:Absent"].folders, vec!["Absent"]);
            assert_eq!(state.installed.len(), 3);
            assert_eq!(state.pinned, pinned);
            assert_eq!(state.ignored, ignored);
            assert_eq!(fs::read_to_string(addons.join("OtherData").join("keep.lua")).unwrap(), "keep other data");

            let packages = build_packages(&state, &catalog, &wow::scan_addons(&root));
            assert_eq!(packages.len(), 2);
            let mut bundle = packages.into_iter().find(|p| p.key == "cat:atlas").unwrap();
            assert_eq!(bundle.folders, vec!["Atlas", "AtlasData", "AtlasLayout"]);
            assert_eq!(bundle.source, Some(Source::Github("author/Atlas".into())));
            assert_eq!(bundle.installed_version.as_deref(), Some(release));
            assert!(bundle.missing_deps.is_empty());
            apply_remote(&mut bundle, remote(release), None);
            assert!(!bundle.update_available);
            assert_eq!(bundle.status, "ok");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn single_addon_updates_keep_legacy_version_matching() {
        let mut package = build_packages(&AppState::default(), &Catalog::default(), &[folder("Single", &[], None)]).pop().unwrap();
        apply_remote(&mut package, remote("v1.0"), None);
        assert_eq!(package.status, "ok");
        assert!(!package.update_available);
        apply_remote(&mut package, remote("1.1"), None);
        assert_eq!(package.status, "update");
        assert!(package.update_available);
    }

    #[test]
    fn group_and_required_dependency_group_ellesmere_modules() {
        let mut core = folder("EllesmereUI", &[], None);
        core.wago = Some("ZKbxbRN1".into());
        core.version = Some("9.6.7".into());
        let folders = vec![
            core,
            grouped_folder("EllesmereUIActionBars", &["EllesmereUI"], "EllesmereUI"),
            grouped_folder("EllesmereUILocales", &["ELLESMEREUI"], "ellesmereui"),
            grouped_folder("EllesmereUIOptions", &["EllesmereUI"], "EllesmereUI"),
        ];
        let pkgs = build_packages(&AppState::default(), &Catalog::default(), &folders);
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].key, "wago:ZKbxbRN1", "the Wago id still names the package");
        assert_eq!(pkgs[0].name, "EllesmereUI");
        assert_eq!(pkgs[0].source, None, "but Wago is not a source any more");
        assert_eq!(pkgs[0].installed_version.as_deref(), Some("9.6.7"));
        assert_eq!(pkgs[0].folders, vec![
            "EllesmereUI", "EllesmereUIActionBars", "EllesmereUILocales", "EllesmereUIOptions",
        ]);
    }

    #[test]
    fn plugins_with_their_own_wago_id_join_their_parent() {
        let catalog: Catalog = serde_json::from_str(r#"{"addons":[
            {"id":"details","name":"Details!","folders":["Details"],"curse":61284}
        ]}"#).unwrap();
        let mut details = folder("Details", &[], None);
        details.curse = Some(61284);
        let mut streamer = folder("Details_Streamer", &["Details"], None);
        streamer.wago = Some("VBNB9MGx".into());
        let mut other = folder("Plater", &["Details"], None);
        other.wago = Some("plater-id".into());
        let folders = vec![details, folder("Details_DataStorage", &["Details"], None), streamer, other];
        let pkgs = build_packages(&AppState::default(), &catalog, &folders);
        assert_eq!(pkgs.len(), 2);
        let d = pkgs.iter().find(|p| p.key == "cat:details").unwrap();
        assert_eq!(d.folders, vec!["Details", "Details_DataStorage", "Details_Streamer"]);
        // A Wago-tagged addon that merely depends on Details stays its own row.
        assert!(pkgs.iter().any(|p| p.key == "wago:plater-id" && p.folders == vec!["Plater"]));
    }

    #[test]
    fn group_requires_an_installed_required_parent() {
        let folders = vec![
            folder("EllesmereUI", &[], None),
            folder("LibStub", &[], None),
            // A group alone does not establish folder ownership.
            grouped_folder("EllesmereUIExtra", &[], "EllesmereUI"),
            // A required dependency alone can be an independent addon/library.
            folder("EllesmereUIPlugin", &["EllesmereUI"], None),
            grouped_folder("OtherAddon", &["LibStub"], "EllesmereUI"),
            // Shared category labels and missing parents are not packages.
            grouped_folder("FirstTool", &["LibStub"], "Tools"),
            grouped_folder("SecondTool", &["LibStub"], "Tools"),
            grouped_folder("OrphanModule", &["MissingCore"], "MissingCore"),
        ];
        let pkgs = build_packages(&AppState::default(), &Catalog::default(), &folders);
        assert_eq!(pkgs.len(), folders.len());
        for f in &folders {
            let pkg = pkgs.iter().find(|p| p.key == format!("folder:{}", f.folder)).unwrap();
            assert_eq!(pkg.folders, vec![f.folder.clone()]);
        }
        let orphan = pkgs.iter().find(|p| p.name == "OrphanModule").unwrap();
        assert_eq!(orphan.missing_deps.len(), 1);
        assert_eq!(orphan.missing_deps[0].folder, "MissingCore");
    }

    #[test]
    fn group_preserves_explicit_package_ownership() {
        let mut st = AppState::default();
        st.installed.insert(
            "github:author/Plugin".into(),
            Installed {
                source: "github".into(), source_id: "author/Plugin".into(), version: "2.0".into(),
                folders: vec!["ManagedPlugin".into()], installed_at: 0,
            },
        );
        let cat: Catalog = serde_json::from_str(r#"{"addons":[
            {"id":"dbm","name":"Deadly Boss Mods","folders":["DBM-Core"]},
            {"id":"dbm-dungeons","name":"DBM Dungeons","folders":["DBM-Party-Forever"]}
        ]}"#).unwrap();
        let mut wago = grouped_folder("WagoPlugin", &["DBM-Core"], "DBM-Core");
        wago.wago = Some("another-project".into());
        let mut curse = grouped_folder("CursePlugin", &["DBM-Core"], "DBM-Core");
        curse.curse = Some(12345);
        let mut wowi = grouped_folder("WowiPlugin", &["DBM-Core"], "DBM-Core");
        wowi.wowi = Some(67890);
        let folders = vec![
            folder("DBM-Core", &[], None),
            grouped_folder("DBM-Party-Forever", &["DBM-Core"], "DBM-Core"),
            grouped_folder("ManagedPlugin", &["DBM-Core"], "DBM-Core"),
            wago, curse, wowi,
        ];
        let pkgs = build_packages(&st, &cat, &folders);
        assert_eq!(pkgs.len(), folders.len());
        for key in ["cat:dbm", "cat:dbm-dungeons", "github:author/Plugin",
            "wago:another-project", "curse:12345", "wowi:67890"] {
            let pkg = pkgs.iter().find(|p| p.key == key).unwrap();
            assert_eq!(pkg.folders.len(), 1, "{key}");
        }
        let managed = pkgs.iter().find(|p| p.key == "github:author/Plugin").unwrap();
        assert!(managed.managed);
        assert_eq!(managed.source, Some(Source::Github("author/Plugin".into())));
    }

    #[test]
    fn group_stops_at_an_identified_parent() {
        let mut st = AppState::default();
        st.installed.insert(
            // Updating an originally standalone addon retains its folder key.
            "folder:ManagedAddon".into(),
            Installed {
                source: "github".into(), source_id: "author/Managed".into(), version: "1.0".into(),
                folders: vec!["ManagedAddon".into()], installed_at: 0,
            },
        );
        let cat: Catalog = serde_json::from_str(r#"{"addons":[
            {"id":"catalogue-addon","name":"Catalogue addon","folders":["CatalogueAddon"]}
        ]}"#).unwrap();
        let mut project = grouped_folder("ProjectAddon", &["SharedFramework"], "SharedFramework");
        project.wago = Some("project-id".into());
        let folders = vec![
            folder("SharedFramework", &[], None),
            grouped_folder("CatalogueAddon", &["SharedFramework"], "SharedFramework"),
            grouped_folder("CatalogueOptions", &["CatalogueAddon"], "CatalogueAddon"),
            grouped_folder("ManagedAddon", &["SharedFramework"], "SharedFramework"),
            grouped_folder("ManagedOptions", &["ManagedAddon"], "ManagedAddon"),
            project,
            grouped_folder("ProjectOptions", &["ProjectAddon"], "ProjectAddon"),
        ];
        let pkgs = build_packages(&st, &cat, &folders);
        assert_eq!(pkgs.len(), 4);
        let framework = pkgs.iter().find(|p| p.key == "folder:SharedFramework").unwrap();
        assert_eq!(framework.folders, vec!["SharedFramework"]);
        for (key, parent, child) in [
            ("cat:catalogue-addon", "CatalogueAddon", "CatalogueOptions"),
            ("folder:ManagedAddon", "ManagedAddon", "ManagedOptions"),
            ("wago:project-id", "ProjectAddon", "ProjectOptions"),
        ] {
            let pkg = pkgs.iter().find(|p| p.key == key).unwrap();
            assert_eq!(pkg.folders, vec![parent, child], "{key}");
        }
        let managed = pkgs.iter().find(|p| p.key == "folder:ManagedAddon").unwrap();
        assert!(managed.managed);
        assert_eq!(managed.source, Some(Source::Github("author/Managed".into())));
        assert_eq!(managed.installed_version.as_deref(), Some("1.0"));
    }

    #[test]
    fn modules_group_under_their_core_without_catalogue() {
        let st = AppState::default();
        let cat = Catalog::default();
        let folders = vec![
            folder("DBM-Core", &[], None),
            folder("DBM-GUI", &["DBM-Core"], None),
            folder("DBM-StatusBarTimers", &["DBM-Core"], None),
            folder("BigWigs", &[], None),
            folder("BigWigs_Core", &["BigWigs"], None),
            folder("BigWigs_Sporefall", &["BigWigs_Core"], None),
            folder("Plater", &[], None),
            folder("LibStub", &[], None),
            folder("SomeAddon", &["LibStub"], None),
            folder("ModuleX", &[], Some("Plater")),
        ];
        let pkgs = build_packages(&st, &cat, &folders);
        let names: Vec<(String, usize)> = pkgs.iter().map(|p| (p.name.clone(), p.folders.len())).collect();
        assert!(names.contains(&("DBM-Core".into(), 3)), "{names:?}");
        assert!(names.contains(&("BigWigs".into(), 3)), "{names:?}");
        assert!(names.contains(&("Plater".into(), 2)), "{names:?}");
        assert!(names.contains(&("LibStub".into(), 1)), "{names:?}");
        assert!(names.contains(&("SomeAddon".into(), 1)), "{names:?}");
        assert_eq!(pkgs.len(), 5);
    }

    #[test]
    fn managed_folders_stay_with_their_package() {
        let mut st = AppState::default();
        st.installed.insert(
            "cat:bigwigs".into(),
            Installed { source: "github".into(), source_id: "x".into(), version: "v1".into(), folders: vec!["BigWigs".into(), "BigWigs_Zone".into()], installed_at: 0 },
        );
        let cat: Catalog = serde_json::from_str(r#"{"addons":[{"id":"bigwigs","name":"BigWigs","github":"a/b","folders":["BigWigs"]}]}"#).unwrap();
        let folders = vec![folder("BigWigs", &[], None), folder("BigWigs_Zone", &[], None)];
        let pkgs = build_packages(&st, &cat, &folders);
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].folders.len(), 2);
        assert_eq!(pkgs[0].installed_version.as_deref(), Some("v1"));
        assert!(pkgs[0].managed);
    }

    #[test]
    fn missing_dependencies_are_reported_and_matched_to_catalogue() {
        let st = AppState::default();
        let cat: Catalog = serde_json::from_str(r#"{"addons":[{"id":"titan","name":"Titan Panel","github":"a/b","folders":["Titan"]}]}"#).unwrap();
        let folders = vec![
            folder("TitanReputation", &["Titan", "Blizzard_Foo", "!BugGrabber"], None),
            folder("BugSack", &["!BugGrabber"], None),
        ];
        let pkgs = build_packages(&st, &cat, &folders);
        let tr = pkgs.iter().find(|p| p.name == "TitanReputation").unwrap();
        let deps: Vec<&str> = tr.missing_deps.iter().map(|d| d.folder.as_str()).collect();
        assert_eq!(deps, vec!["Titan", "!BugGrabber"]);
        assert_eq!(tr.missing_deps[0].catalog_id.as_deref(), Some("titan"));
        assert!(tr.missing_deps[1].catalog_id.is_none());
    }

    #[test]
    fn managed_source_wins_and_github_key_is_used() {
        let mut st = AppState::default();
        st.installed.insert(
            "github:someone/Thing".into(),
            Installed { source: "github".into(), source_id: "someone/Thing".into(), version: "2.0".into(), folders: vec!["Thing".into()], installed_at: 0 },
        );
        let pkgs = build_packages(&st, &Catalog::default(), &[folder("Thing", &[], None)]);
        assert_eq!(pkgs[0].key, "github:someone/Thing");
        assert_eq!(pkgs[0].source, Some(Source::Github("someone/Thing".into())));
    }
}

#[cfg(test)]
mod redact_tests {
    use super::redact_paths;

    #[test]
    fn reports_do_not_show_a_windows_username() {
        let text = "Exe: C:\\Users\\SomeOne\\AppData\\Local\\AddonForge\\addonforge.exe\nInstall: C:/Users/SomeOne/Games/World of Warcraft";
        let out = redact_paths(text);
        assert!(!out.contains("SomeOne"), "{out}");
        assert!(out.contains("<user>"));
    }
}

#[cfg(test)]
mod moved_repo_tests {
    use super::*;

    fn entry() -> CatalogEntry {
        CatalogEntry {
            id: "easyfind".into(),
            name: "EasyFind".into(),
            github: Some("fallenguards/EasyFind".into()),
            github_moved_from: vec!["wowaddonmaker/EasyFind".into()],
            ..Default::default()
        }
    }

    fn saved(repo: &str) -> Installed {
        Installed { source: "github".into(), source_id: repo.into(), ..Default::default() }
    }

    #[test]
    fn a_saved_install_on_a_moved_repo_follows_the_catalogue() {
        let e = entry();
        let src = pick_source(Some(&e), &AddonFolder::default(), Some(&saved("wowaddonmaker/EasyFind")));
        assert!(matches!(src, Some(Source::Github(r)) if r == "fallenguards/EasyFind"));
        // The old name matches whatever its case.
        let src = pick_source(Some(&e), &AddonFolder::default(), Some(&saved("WowAddonMaker/easyfind")));
        assert!(matches!(src, Some(Source::Github(r)) if r == "fallenguards/EasyFind"));
    }

    #[test]
    fn a_saved_install_on_a_deleted_repo_stops_asking_github() {
        // MinimapButtonButton: the repo is gone and CurseForge opts out.
        let gone = CatalogEntry {
            id: "minimap-button-button".into(),
            name: "MinimapButtonButton".into(),
            curse: Some(446096),
            curse_locked: true,
            github_gone: vec!["syndenbock/MinimapButtonButton".into()],
            ..Default::default()
        };
        let src = pick_source(Some(&gone), &AddonFolder::default(), Some(&saved("Syndenbock/minimapbuttonbutton")));
        assert!(!matches!(src, Some(Source::Github(_))), "{src:?}");
        // With another source in the entry, that one is used.
        let wowi = CatalogEntry { wowi: Some(12345), ..gone.clone() };
        let src = pick_source(Some(&wowi), &AddonFolder::default(), Some(&saved("syndenbock/MinimapButtonButton")));
        assert!(matches!(src, Some(Source::Wowi(12345))), "{src:?}");
        // A different repo the user chose is untouched.
        let src = pick_source(Some(&gone), &AddonFolder::default(), Some(&saved("someone/MinimapButtonButton")));
        assert!(matches!(src, Some(Source::Github(r)) if r == "someone/MinimapButtonButton"));
    }

    #[test]
    fn a_repo_the_user_chose_is_still_kept() {
        let e = entry();
        // A fork the user installed from a link is not a moved name, so it stays.
        let src = pick_source(Some(&e), &AddonFolder::default(), Some(&saved("someone/EasyFind-fork")));
        assert!(matches!(src, Some(Source::Github(r)) if r == "someone/EasyFind-fork"));
    }
}

#[cfg(test)]
mod local_zip_tests {
    use super::*;
    use std::fs;
    use std::io::Write as _;

    /// A throwaway game folder with an empty AddOns, a Downloads folder where
    /// the user's zips are, and the staging folder downloads use. Removed on drop.
    struct Scratch {
        root: PathBuf,
        install: String,
        downloads: PathBuf,
        staging: PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("af-localzip-{name}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let install = root.join("_forever_");
            fs::create_dir_all(install.join("Interface").join("AddOns")).unwrap();
            let downloads = root.join("Downloads");
            fs::create_dir_all(&downloads).unwrap();
            Scratch { install: install.to_string_lossy().to_string(), staging: root.join("staging"), downloads, root }
        }

        fn addons(&self) -> PathBuf {
            addons_dir(&self.install)
        }

        /// A zip in Downloads, the way a browser leaves it.
        fn zip(&self, name: &str, entries: &[(&str, &[u8])]) -> PathBuf {
            let path = self.downloads.join(name);
            let mut w = zip::ZipWriter::new(fs::File::create(&path).unwrap());
            for (entry, body) in entries {
                w.start_file(*entry, zip::write::SimpleFileOptions::default()).unwrap();
                w.write_all(body).unwrap();
            }
            w.finish().unwrap();
            path
        }

        /// What `install_local` does once it holds the addons lock.
        fn install(&self, zip: &Path, st: &AppState, cat: &Catalog, allow_non_forever: bool) -> Result<(String, Installed), String> {
            let staged = install::stage_local(zip, &self.staging).map_err(|e| format!("{e:#}"))?;
            let name = zip.file_name().unwrap().to_string_lossy().to_string();
            place_local_zip(&staged, &self.install, &name, st, cat, allow_non_forever)
        }

        fn packages(&self, st: &AppState, cat: &Catalog) -> Vec<Package> {
            build_packages(st, cat, &wow::scan_addons(Path::new(&self.install)))
        }

        fn addon_folders(&self) -> Vec<String> {
            let mut names: Vec<String> =
                fs::read_dir(self.addons()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
            names.sort();
            names
        }

        fn staged_left(&self) -> usize {
            fs::read_dir(&self.staging).map(|d| d.count()).unwrap_or(0)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_preview_says_what_a_zip_would_do_and_changes_nothing() {
        let s = Scratch::new("preview");
        let zip = s.zip(
            "NetherSuite-1.2.3.zip",
            &[("NetherSuite-1.2.3/NetherSuite.toc", nether_toc("1.2.3").as_bytes()), ("NetherSuite-1.2.3/core.lua", b"-- core")],
        );
        let st = AppState::default();
        let cat = Catalog::default();
        let p = preview_zip_file(&zip, &s.staging, &s.install, &st, &cat, &s.packages(&st, &cat)).unwrap();
        assert_eq!((p.name.as_str(), p.version.as_str(), p.forever), ("NetherSuite", "1.2.3", true));
        assert_eq!(p.folders, vec![ZipFolder { name: "NetherSuite".into(), replaces: None, replaces_unmanaged: false }]);
        assert_eq!(p.sha256, install::sha256_file(&zip).unwrap());
        assert!(s.addon_folders().is_empty(), "nothing was installed");
        assert_eq!(s.staged_left(), 0, "the copy and the scratch folder are gone");
        assert!(zip.exists(), "the user's file is untouched");
    }

    #[test]
    fn a_preview_names_what_would_be_replaced_and_whose_it_is() {
        let s = Scratch::new("preview-replace");
        // A folder the user put there by hand.
        fs::create_dir_all(s.addons().join("Bagger")).unwrap();
        fs::write(s.addons().join("Bagger").join("Bagger.toc"), "## Interface: 16001\n## Title: Bagger\n").unwrap();
        let mut st = AppState::default();
        let cat = Catalog::default();
        // And one AddonForge installed from an earlier zip.
        let first = s.zip("NetherSuite-1.0.zip", &[("NetherSuite/NetherSuite.toc", nether_toc("1.0").as_bytes())]);
        let (key, rec) = s.install(&first, &st, &cat, false).unwrap();
        record_install(&mut st, &key, &rec);
        let zip = s.zip(
            "Both.zip",
            &[
                ("NetherSuite/NetherSuite.toc", nether_toc("1.1").as_bytes()),
                ("Bagger/Bagger.toc", b"## Interface: 16001\n## Title: Bagger\n## Version: 2\n"),
            ],
        );
        let p = preview_zip_file(&zip, &s.staging, &s.install, &st, &cat, &s.packages(&st, &cat)).unwrap();
        let by_name = |n: &str| p.folders.iter().find(|f| f.name == n).unwrap().clone();
        let nether = by_name("NetherSuite");
        assert!(nether.replaces.as_deref().unwrap().contains("installed from a zip file (NetherSuite-1.0.zip)"), "{nether:?}");
        assert!(!nether.replaces_unmanaged);
        let bagger = by_name("Bagger");
        assert!(bagger.replaces.as_deref().unwrap().contains("not installed by AddonForge"), "{bagger:?}");
        assert!(bagger.replaces_unmanaged, "replacing it deletes it, and the preview says so");
    }

    #[test]
    fn a_preview_names_folders_made_for_another_edition_and_scripts_left_out() {
        let s = Scratch::new("preview-edition");
        let st = AppState::default();
        let cat = Catalog::default();
        // The Retail main file from CurseForge's project page, plus a folder
        // that ships a _Forever TOC beside its Retail one, plus a helper script.
        let zip = s.zip(
            "Leatrix_Plus-12.1.20.zip",
            &[
                ("Leatrix_Plus/Leatrix_Plus.toc", b"## Interface: 120105, 120107\n## Version: 12.1.20\n"),
                ("Dual/Dual.toc", b"## Interface: 120107\n"),
                ("Dual/Dual_Forever.toc", b"## Interface: 16001\n"),
                ("Dual/tools/locale.py", b"print('x')\n"),
            ],
        );
        let p = preview_zip_file(&zip, &s.staging, &s.install, &st, &cat, &[]).unwrap();
        assert_eq!(
            p.wrong_edition,
            vec![WrongEdition { folder: "Leatrix_Plus".into(), made_for: vec!["Retail 12.1.5".into(), "Retail 12.1.7".into()] }]
        );
        assert!(p.forever, "Dual has a Forever TOC, so the zip as a whole is no NOT_FOREVER case");
        assert!(p.game.starts_with("WoW: Forever"), "{}", p.game);
        assert_eq!(p.skipped, vec!["Dual/tools/locale.py"]);
        assert_eq!(s.staged_left(), 0);
        assert_eq!(game_words("forever", Some(&("1.60.1".into(), 16001))), "WoW: Forever 1.60.1");
        assert_eq!(game_words("classic_era", None), "this game");
    }

    #[test]
    fn a_preview_refuses_what_the_install_would_and_leaves_nothing_behind() {
        let s = Scratch::new("preview-refuse");
        let st = AppState::default();
        let cat = Catalog::default();
        let evil = s.zip("Evil.zip", &[("Evil/Evil.toc", b"## Interface: 16001\n"), ("Evil/helper.exe", b"MZ\x90\0")]);
        let err = preview_zip_file(&evil, &s.staging, &s.install, &st, &cat, &[]).unwrap_err().to_string();
        assert!(err.contains("SAFETY"), "{err}");
        assert_eq!(s.staged_left(), 0);
        // No Forever TOC is not a refusal: the preview reports it for the user to decide.
        let classic = s.zip("Classic.zip", &[("Classic/Classic.toc", b"## Interface: 11508\n## Title: Classic\n")]);
        let p = preview_zip_file(&classic, &s.staging, &s.install, &st, &cat, &[]).unwrap();
        assert!(!p.forever);
        // A folder another installed package owns.
        let mut owned = AppState::default();
        owned.installed.insert(
            "github:a/Shared".into(),
            Installed { source: "github".into(), source_id: "a/Shared".into(), version: "1".into(), folders: vec!["Shared".into()], installed_at: 1 },
        );
        fs::create_dir_all(s.addons().join("Shared")).unwrap();
        fs::write(s.addons().join("Shared").join("Shared.toc"), "## Interface: 16001\n").unwrap();
        let toc: &[u8] = b"## Interface: 16001\n";
        let other = s.zip("Mine.zip", &[("Mine/Mine.toc", toc), ("Shared/Shared.toc", toc)]);
        let err = preview_zip_file(&other, &s.staging, &s.install, &owned, &cat, &[]).unwrap_err().to_string();
        assert!(err.starts_with("cannot replace addon folder Shared: it belongs to github:a/Shared"), "{err}");
        assert_eq!(s.staged_left(), 0);
        // The install refuses the same zip in the same words.
        let installed = s.install(&other, &owned, &cat, false).unwrap_err();
        assert!(installed.contains("cannot replace addon folder Shared: it belongs to github:a/Shared"), "{installed}");
    }

    #[test]
    fn an_install_holds_the_zip_to_its_preview() {
        let s = Scratch::new("preview-hash");
        let zip = s.zip("A.zip", &[("A/A.toc", b"## Interface: 16001\n")]);
        let previewed = install::sha256_file(&zip).unwrap();
        assert_eq!(check_previewed(&zip, &previewed, "A.zip"), Ok(()));
        let changed = s.zip("A.zip", &[("A/A.toc", b"## Interface: 16001\n## Version: 2\n")]);
        let err = check_previewed(&changed, &previewed, "A.zip").unwrap_err();
        assert!(err.starts_with("A.zip changed after its preview"), "{err}");
    }

    fn nether_toc(version: &str) -> String {
        format!("## Interface: 16001\n## Title: NetherSuite\n## Version: {version}\n## X-Curse-Project-ID: 990001\n")
    }

    #[test]
    fn a_zip_installs_as_a_managed_package_the_app_never_updates() {
        let s = Scratch::new("managed");
        let toc = nether_toc("1.2.3");
        let zip = s.zip(
            "NetherSuite-1.2.3.zip",
            &[("NetherSuite-1.2.3/NetherSuite.toc", toc.as_bytes()), ("NetherSuite-1.2.3/core.lua", b"-- core")],
        );
        let mut st = AppState::default();
        let cat = Catalog::default();
        let (key, rec) = s.install(&zip, &st, &cat, false).unwrap();
        assert_eq!(key, "curse:990001", "the key the row already had, from the TOC's CurseForge id");
        assert_eq!((rec.source.as_str(), rec.source_id.as_str(), rec.version.as_str()), ("local", "NetherSuite-1.2.3.zip", "1.2.3"));
        assert_eq!(rec.folders, vec!["NetherSuite"], "installed under the TOC's name, not the zip's folder name");
        assert!(s.addons().join("NetherSuite").join("core.lua").exists());
        assert!(zip.exists(), "the user's zip stays where it was");
        assert_eq!(s.staged_left(), 0, "the staged copy is gone");
        assert!(!s.addons().join(install::TMP_DIR).exists());

        record_install(&mut st, &key, &rec);
        let pkgs = s.packages(&st, &cat);
        assert_eq!(pkgs.len(), 1);
        let p = &pkgs[0];
        assert_eq!(p.key, key);
        assert!(p.managed, "pinning and removal treat it as AddonForge's own");
        assert_eq!(p.from_zip.as_deref(), Some("NetherSuite-1.2.3.zip"));
        assert_eq!(p.source, None, "nothing to update it from");
        assert_eq!(p.status, "local");
        assert_eq!(p.source_label, "Zip file");
        assert_eq!(p.curse_id, Some(990001), "the TOC's CurseForge id is kept for the listing");
        assert_eq!(p.source_url.as_deref(), Some("https://www.curseforge.com/projects/990001"));
        assert_eq!(p.installed_version.as_deref(), Some("1.2.3"));
        assert_eq!(p.note, local_note("NetherSuite-1.2.3.zip"));
        assert!(p.note.contains("doesn't update it"), "{}", p.note);
        assert!(update_source(p).unwrap_err().contains("installed from a zip file"));
        // Whatever the TOC names, a zip install has no source to fall back on.
        let toc_ids = AddonFolder { curse: Some(990001), website: Some("https://github.com/a/b".into()), ..Default::default() };
        assert!(pick_source(None, &toc_ids, st.installed.get(&key)).is_none());
    }

    #[test]
    fn a_catalogue_addon_from_a_zip_keeps_its_identity_and_still_has_no_source() {
        let s = Scratch::new("catalogue");
        let cat: Catalog = serde_json::from_str(
            r#"{"addons":[{"id":"nether","name":"NetherSuite","github":"someone/NetherSuite","curse":990001,"folders":["NetherSuite"]}]}"#,
        )
        .unwrap();
        let toc = nether_toc("1.2.3");
        let zip = s.zip("NetherSuite.zip", &[("NetherSuite/NetherSuite.toc", toc.as_bytes())]);
        let mut st = AppState::default();
        let (key, rec) = s.install(&zip, &st, &cat, false).unwrap();
        assert_eq!(key, "cat:nether");
        record_install(&mut st, &key, &rec);
        let p = s.packages(&st, &cat).remove(0);
        assert_eq!(p.catalog_id.as_deref(), Some("nether"), "the catalogue row shows it as installed");
        assert_eq!(p.source, None, "the catalogue's GitHub source is not taken up for a zip");
        assert_eq!(p.status, "local");
        assert_eq!(p.name, "NetherSuite");
        // Installing it from a real source later takes over the same package.
        assert_eq!(key_for_source(&cat, &st, &Source::Github("someone/NetherSuite".into()), None), "cat:nether");
    }

    #[test]
    fn a_newer_zip_replaces_the_files_and_keeps_the_package_and_its_pin() {
        let s = Scratch::new("reinstall");
        let cat = Catalog::default();
        let mut st = AppState::default();
        let v1 = nether_toc("1.2.3");
        let zip = s.zip("NetherSuite-1.2.3.zip", &[("NetherSuite/NetherSuite.toc", v1.as_bytes()), ("NetherSuite/old.lua", b"old")]);
        let (key, rec) = s.install(&zip, &st, &cat, false).unwrap();
        record_install(&mut st, &key, &rec);
        st.pinned.insert(key.clone());
        let v2 = nether_toc("1.3.0");
        let zip = s.zip(
            "NetherSuite-1.3.0.zip",
            &[("NetherSuite-1.3.0/NetherSuite.toc", v2.as_bytes()), ("NetherSuite-1.3.0/new.lua", b"new")],
        );
        let (again, rec) = s.install(&zip, &st, &cat, false).unwrap();
        assert_eq!(again, key, "the managed owner of the folders is the package");
        assert_eq!(rec.version, "1.3.0");
        record_install(&mut st, &again, &rec);
        assert!(s.addons().join("NetherSuite").join("new.lua").exists());
        assert!(!s.addons().join("NetherSuite").join("old.lua").exists());
        let p = s.packages(&st, &cat).remove(0);
        assert!(p.pinned, "the pin carries over");
        assert_eq!(p.installed_version.as_deref(), Some("1.3.0"));
        assert_eq!(p.from_zip.as_deref(), Some("NetherSuite-1.3.0.zip"));
    }

    #[test]
    fn its_real_source_takes_over_a_zip_install_with_another_key() {
        let s = Scratch::new("takeover");
        let cat = Catalog::default();
        let mut st = AppState::default();
        // Not in the catalogue and no provider id: only a GitHub website in its TOC.
        let toc = |v: &str| format!("## Interface: 16001\n## Version: {v}\n## X-Website: https://github.com/owner/Foo\n");
        let v1 = toc("1.0");
        let zip = s.zip("Foo-1.0.zip", &[("Foo/Foo.toc", v1.as_bytes()), ("Foo/old.lua", b"old")]);
        let (zip_key, rec) = s.install(&zip, &st, &cat, false).unwrap();
        assert_eq!(zip_key, "folder:Foo");
        record_install(&mut st, &zip_key, &rec);
        st.pinned.insert(zip_key.clone());
        // Installed from GitHub, it gets GitHub's key, which the zip's record does not have.
        let src = Source::Github("owner/Foo".into());
        let key = key_for_source(&cat, &st, &src, None);
        assert_eq!(key, "github:owner/Foo");
        // A GitHub release, placed the way `install_from` places it.
        let v2 = toc("1.1");
        let release = s.zip("release.zip", &[("Foo-1.1/Foo.toc", v2.as_bytes()), ("Foo-1.1/new.lua", b"new")]);
        let protected = protected_package_folders(&st, &[], &key);
        let (placed, taken) =
            install::place_planned(&release, &s.addons(), |found| Ok(takeover_plan(&st, protected, found))).unwrap();
        let folders = placed.folders;
        assert_eq!(taken.as_deref(), Some("folder:Foo"));
        let rec = Installed { source: src.kind().into(), source_id: src.id(), version: "1.1".into(), folders, installed_at: 0 };
        record_taking_over(&mut st, &key, &rec, taken.as_deref());
        assert!(!st.installed.contains_key("folder:Foo"), "the zip's record is gone");
        assert!(st.pinned.contains(&key) && !st.pinned.contains("folder:Foo"), "its pin carries over");
        assert!(s.addons().join("Foo").join("new.lua").exists());
        assert!(!s.addons().join("Foo").join("old.lua").exists());
        let p = s.packages(&st, &cat).remove(0);
        assert_eq!(p.key, key);
        assert_eq!(p.source, Some(src), "updatable again");
        assert_eq!(p.from_zip, None);
        assert!(p.managed && p.pinned);
    }

    #[test]
    fn a_zip_install_gives_way_only_to_an_archive_that_replaces_all_of_it_and_nothing_else() {
        let found = |names: &[&str]| -> Vec<install::Found> { names.iter().map(|n| (PathBuf::new(), n.to_string())).collect() };
        let record = |source: &str, folders: &[&str]| Installed {
            source: source.into(),
            source_id: "x".into(),
            version: "1".into(),
            folders: folders.iter().map(|f| f.to_string()).collect(),
            installed_at: 0,
        };
        let mut st = AppState::default();
        st.installed.insert("folder:Foo".into(), record(LOCAL_SOURCE, &["Foo", "FooData"]));
        st.installed.insert("github:a/Shared".into(), record("github", &["Shared"]));
        st.installed.insert("github:a/Bar".into(), record("github", &["Bar"]));
        let protected = protected_package_folders(&st, &[], "github:owner/Foo");
        let plan = |names: &[&str]| takeover_plan(&st, protected.clone(), &found(names));
        // All of the zip's folders, nothing of anyone else's: taken over, and only it.
        let (left, taken) = plan(&["Foo", "FOODATA"]);
        assert_eq!(taken.as_deref(), Some("folder:Foo"));
        assert!(!left.values().any(|owner| owner == "folder:Foo"));
        assert_eq!(left.get("shared").map(String::as_str), Some("github:a/Shared"), "other packages stay protected");
        // Part of the zip install: not the same addon, so it stays protected.
        let (left, taken) = plan(&["Foo"]);
        assert_eq!(taken, None);
        assert_eq!(left.get("foo").map(String::as_str), Some("folder:Foo"));
        // Another package's folder in the archive as well: nothing is taken over.
        assert_eq!(plan(&["Foo", "FooData", "Shared"]).1, None);
        // An install from a real source is never taken over this way.
        assert_eq!(plan(&["Bar"]).1, None);
        // And with no owner at all there is nothing to take over.
        assert_eq!(plan(&["New"]).1, None);
    }

    #[test]
    fn a_zip_never_takes_a_folder_that_belongs_to_another_package() {
        let s = Scratch::new("owned");
        let shared = s.addons().join("Shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("Shared.toc"), "## Interface: 16001\n").unwrap();
        fs::write(shared.join("keep.lua"), "installed from GitHub").unwrap();
        let mut st = AppState::default();
        st.installed.insert(
            "github:a/Shared".into(),
            Installed { source: "github".into(), source_id: "a/Shared".into(), version: "1".into(), folders: vec!["Shared".into()], installed_at: 0 },
        );
        let toc: &[u8] = b"## Interface: 16001\n";
        let zip = s.zip("Mine.zip", &[("Mine/Mine.toc", toc), ("Shared/Shared.toc", toc), ("Shared/evil.lua", b"replaced")]);
        let err = s.install(&zip, &st, &Catalog::default(), false).unwrap_err();
        assert!(err.contains("cannot replace addon folder Shared: it belongs to github:a/Shared"), "{err}");
        assert_eq!(fs::read_to_string(shared.join("keep.lua")).unwrap(), "installed from GitHub");
        assert!(!shared.join("evil.lua").exists());
        assert_eq!(s.addon_folders(), vec!["Shared"], "nothing else was placed either");
    }

    #[test]
    fn a_malformed_zip_from_disk_is_refused_by_the_same_checks_as_a_download() {
        let toc: &[u8] = b"## Interface: 16001\n## Version: 1\n";
        /// (case name, zip entries as (name, bytes), part of the expected error)
        type Case<'a> = (&'a str, &'a [(&'a str, &'a [u8])], &'a str);
        let cases: &[Case] = &[
            ("stream", &[("Foo/Foo.toc", toc), ("Foo/notes.lua:payload.exe", b"MZ")], "cannot store"),
            ("device", &[("Foo/Foo.toc", toc), ("Foo/CON", b"x")], "cannot store"),
            ("escape", &[("Foo/Foo.toc", toc), ("../escape.lua", b"x")], "unsafe path"),
            ("exe", &[("Foo/Foo.toc", toc), ("Foo/helper.exe", b"MZ\0\0")], "SAFETY"),
            ("disguised", &[("Foo/Foo.toc", toc), ("Foo/readme", b"MZ\x90\0")], "Windows executable in disguise"),
            ("nameless", &[("Wrap-1.0/.toc", toc), ("Wrap-1.0/x.lua", b"x")], "suspicious folder name"),
            ("twice", &[("Shared-1.0/Shared.toc", toc), ("Shared-2.0/Shared_Forever.toc", toc)], "two addon folders named Shared"),
            ("no-toc", &[("Foo/readme.txt", b"x")], "none contains a .toc"),
        ];
        for (name, entries, expect) in cases {
            let s = Scratch::new(name);
            let keep = s.addons().join("Keep");
            fs::create_dir_all(&keep).unwrap();
            fs::write(keep.join("Keep.toc"), "## Interface: 16001\n").unwrap();
            let zip = s.zip(&format!("{name}.zip"), entries);
            let err = s.install(&zip, &AppState::default(), &Catalog::default(), true).unwrap_err();
            assert!(err.contains(expect), "{name}: {err}");
            assert_eq!(s.addon_folders(), vec!["Keep"], "{name}: AddOns is as it was");
            assert!(keep.join("Keep.toc").exists());
            assert!(!s.root.join("escape.lua").exists() && !s.addons().join("escape.lua").exists(), "{name}");
            assert_eq!(s.staged_left(), 0, "{name}: no staged copy is left");
            assert!(zip.exists(), "{name}: the user's zip is left alone");
        }
        // Not a zip at all, whatever its name says.
        let s = Scratch::new("garbage");
        let fake = s.downloads.join("Addon.zip");
        fs::write(&fake, "this is not a zip").unwrap();
        let err = s.install(&fake, &AppState::default(), &Catalog::default(), true).unwrap_err();
        assert!(err.contains("not a valid zip"), "{err}");
        assert!(s.addon_folders().is_empty());
        assert_eq!(s.staged_left(), 0);
        // And only a .zip is taken at all.
        let txt = s.downloads.join("notes.txt");
        fs::write(&txt, "text").unwrap();
        assert!(s.install(&txt, &AppState::default(), &Catalog::default(), true).unwrap_err().contains("choose a .zip file"));
    }

    #[test]
    fn a_zip_with_no_forever_toc_asks_before_installing() {
        let s = Scratch::new("flavour");
        let zip = s.zip("Classic.zip", &[("Classic/Classic.toc", b"## Interface: 11507\n## Version: 2.0\n")]);
        let err = s.install(&zip, &AppState::default(), &Catalog::default(), false).unwrap_err();
        assert_eq!(err, "NOT_FOREVER", "the UI asks the same question as for a download");
        assert!(s.addon_folders().is_empty(), "nothing moved before the question");
        let (_, rec) = s.install(&zip, &AppState::default(), &Catalog::default(), true).unwrap();
        assert_eq!(rec.folders, vec!["Classic"]);
        // A Forever TOC is enough, interface number or not.
        let zip = s.zip("Forever.zip", &[("Forever/Forever_Forever.toc", b"## Version: 1\n")]);
        assert!(s.install(&zip, &AppState::default(), &Catalog::default(), false).is_ok());
    }

    #[test]
    fn a_newer_curseforge_release_of_a_zip_install_is_reported_never_offered() {
        let listing = |id: u64, name: &str| -> sources::curseforge::ModInfo {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "latestFiles": [{
                    "id": 1, "displayName": name, "fileName": format!("{name}.zip"), "releaseType": 1,
                    "fileDate": "2026-11-01T00:00:00Z",
                    "sortableGameVersions": [{ "gameVersionTypeId": sources::curseforge::FOREVER_TYPE }]
                }]
            }))
            .unwrap()
        };
        sources::curseforge::remember_for_tests(&[
            listing(990011, "NetherSuite-1.3.0"),
            listing(990012, "NetherSuite-1.2.3"),
            listing(990013, "NetherSuite-1.2.0"),
        ]);
        let from_zip = |id: u64| {
            let mut st = AppState::default();
            st.installed.insert(
                format!("curse:{id}"),
                Installed {
                    source: LOCAL_SOURCE.into(),
                    source_id: "NetherSuite-1.2.3.zip".into(),
                    version: "1.2.3".into(),
                    folders: vec!["NetherSuite".into()],
                    installed_at: 0,
                },
            );
            let folder = AddonFolder {
                folder: "NetherSuite".into(),
                title: "NetherSuite".into(),
                version: Some("1.2.3".into()),
                curse: Some(id),
                interfaces: vec![16001],
                forever_interface: true,
                ..Default::default()
            };
            let mut p = build_packages(&st, &Catalog::default(), &[folder]).remove(0);
            assert_eq!(p.status, "local");
            curse_listing_into(&mut p, false);
            p
        };
        let newer = from_zip(990011);
        assert_eq!(newer.status, "curse-update");
        assert_eq!(
            newer.note,
            "NetherSuite-1.3.0 is on CurseForge; you have 1.2.3. On CurseForge, pick the file marked Forever, not the main Download button. Then use Install from zip."
        );
        assert_eq!(newer.source, None, "reported, never offered as an update");
        assert!(update_source(&newer).is_err());
        for id in [990012, 990013] {
            let p = from_zip(id);
            assert_eq!(p.status, "local", "{id}: not newer, so nothing to do");
            assert_eq!(p.note, local_note("NetherSuite-1.2.3.zip"), "{id}");
        }
    }
}

#[cfg(test)]
mod network_gate_tests {
    use super::*;

    fn app_with(policy: net::Policy) -> Shared {
        // No host is allowed: whatever the check does try to send is refused
        // and listed, so the test can see what was attempted. Nothing leaves
        // this machine.
        let net = net::Net::for_tests(&[]);
        net.set_policy(policy);
        Arc::new(App {
            net,
            state: Mutex::new(AppState::default()),
            catalog: Mutex::new(None),
            stats: Mutex::new(None),
            icon_cache: Mutex::new(HashMap::new()),
            secrets: Err("not used in tests".into()),
        })
    }

    /// A GitHub addon and a Tukui addon, as a scan finds them.
    fn packages() -> (Catalog, Vec<Package>) {
        let cat: Catalog = serde_json::from_str(
            r#"{"addons":[
                {"id":"atlas","name":"Atlas","github":"author/Atlas","folders":["Atlas"]},
                {"id":"elvui","name":"ElvUI","tukui":"elvui","folders":["ElvUI"]}
            ]}"#,
        )
        .unwrap();
        let folders = ["Atlas", "ElvUI"].map(|name| AddonFolder {
            folder: name.into(),
            title: name.into(),
            version: Some("1.0".into()),
            interfaces: vec![16001],
            forever_interface: true,
            ..Default::default()
        });
        let pkgs = build_packages(&AppState::default(), &cat, &folders);
        (cat, pkgs)
    }

    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    #[test]
    fn offline_the_update_check_asks_nothing_and_says_why() {
        let app = app_with(net::Policy { offline: true, ..Default::default() });
        let (cat, mut pkgs) = packages();
        assert_eq!(pkgs.len(), 2);
        run(check_all(app.clone(), &mut pkgs, &cat));
        for p in &pkgs {
            assert_eq!(p.status, "unknown", "{}", p.key);
            assert!(p.note.contains("offline mode is on"), "{}: {}", p.key, p.note);
        }
        assert!(app.net.snapshot().entries.is_empty(), "nothing was attempted");
    }

    #[test]
    fn a_switched_off_source_is_skipped_and_the_others_are_checked() {
        let app = app_with(net::Policy { github: false, ..Default::default() });
        let (cat, mut pkgs) = packages();
        run(check_all(app.clone(), &mut pkgs, &cat));
        let atlas = pkgs.iter().find(|p| p.key == "cat:atlas").unwrap();
        assert_eq!(atlas.status, "unknown");
        assert!(atlas.note.contains("GitHub is switched off"), "{}", atlas.note);
        // ElvUI's check went to the gate (and was refused there: this test allows no host).
        let elvui = pkgs.iter().find(|p| p.key == "cat:elvui").unwrap();
        assert_eq!(elvui.status, "error", "{}", elvui.note);
        let tried: Vec<net::Purpose> = app.net.snapshot().entries.iter().map(|e| e.purpose).collect();
        assert_eq!(tried, [net::Purpose::Tukui]);
    }
}
