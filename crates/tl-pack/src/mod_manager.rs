//! Modrinth version lookup and required-dependency traversal adapted from
//! VN Launcher (MIT), see third_party/vn-launcher/LICENSE.
use crate::modrinth::{approved_modrinth_url, stage_copy};
use reqwest::blocking::Client;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::Path,
    sync::atomic::AtomicBool,
    time::Duration,
};

const MAX_MODS: usize = 64;
const MAX_FILE: u64 = 256 * 1024 * 1024;
const MAX_TOTAL: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Selection {
    pub minecraft: String,
    pub forge: String,
}

impl Selection {
    pub fn validate(&self) -> Result<(), String> {
        tl_loader::forge_family::reviewed_forge_release(&self.minecraft, &self.forge)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[derive(Deserialize)]
struct Project {
    project_type: String,
    client_side: String,
}

#[derive(Deserialize)]
struct Version {
    id: String,
    project_id: String,
    version_number: String,
    version_type: String,
    loaders: Vec<String>,
    game_versions: Vec<String>,
    files: Vec<Download>,
    dependencies: Vec<Dependency>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Download {
    filename: String,
    url: String,
    size: u64,
    hashes: Hashes,
    primary: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Hashes {
    sha512: String,
}

#[derive(Deserialize)]
struct Dependency {
    project_id: Option<String>,
    version_id: Option<String>,
    dependency_type: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct PlannedMod {
    project_id: String,
    version_id: String,
    version_number: String,
    version_type: String,
    file: Download,
}

/// Plans are constructed in Rust from provider metadata; IPC only returns a
/// view and later refers to that stored plan by an opaque ID.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct InstallPlan(ReceiptInventory);

impl InstallPlan {
    pub fn selection(&self) -> &Selection {
        self.0.selection()
    }

    pub fn digest(&self) -> Result<String, String> {
        self.0.digest()
    }

    pub(crate) fn inventory(&self) -> &ReceiptInventory {
        &self.0
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReceiptInventory {
    selection: Selection,
    mods: Vec<PlannedMod>,
}

impl ReceiptInventory {
    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    pub fn digest(&self) -> Result<String, String> {
        let encoded = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        Ok(format!("{:x}", Sha256::digest(encoded)))
    }
}

fn api_client() -> Result<Client, String> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .user_agent("1doiliemkhoet/tlauchcraft (https://github.com/1doiliemkhoet/tlauchcraft)")
        .build()
        .map_err(|e| e.to_string())
}

fn valid_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 32 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err("Invalid Modrinth ID".into());
    }
    Ok(())
}

fn get<T: DeserializeOwned>(
    client: &Client,
    endpoint: &str,
    query: &[(&str, String)],
) -> Result<T, String> {
    let response = client
        .get(format!("https://api.modrinth.com/v2/{endpoint}"))
        .query(query)
        .send()
        .map_err(|_| "Cannot reach Modrinth")?;
    if !response.status().is_success() {
        return Err(format!("Modrinth returned HTTP {}", response.status()));
    }
    const LIMIT: u64 = 2 * 1024 * 1024;
    let mut body = Vec::new();
    response
        .take(LIMIT + 1)
        .read_to_end(&mut body)
        .map_err(|_| "Cannot read Modrinth metadata")?;
    if body.len() as u64 > LIMIT {
        return Err("Modrinth metadata exceeds size limit".into());
    }
    serde_json::from_slice(&body).map_err(|_| "Invalid Modrinth metadata".into())
}

pub fn versions(selection: &Selection, project: &str) -> Result<Vec<VersionChoice>, String> {
    selection.validate()?;
    valid_id(project)?;
    let client = api_client()?;
    check_project(&client, project)?;
    Ok(project_versions(&client, selection, project)?
        .into_iter()
        .map(|version| VersionChoice {
            id: version.id,
            version_number: version.version_number,
            version_type: version.version_type,
        })
        .collect())
}

#[derive(Serialize)]
pub struct VersionChoice {
    id: String,
    version_number: String,
    version_type: String,
}

fn check_project(client: &Client, id: &str) -> Result<(), String> {
    let project: Project = get(client, &format!("project/{id}"), &[])?;
    if project.project_type != "mod"
        || !matches!(project.client_side.as_str(), "required" | "optional")
    {
        return Err(format!(
            "Project {id} does not declare Minecraft client mod support"
        ));
    }
    Ok(())
}

fn matches_selection(version: &Version, selection: &Selection) -> bool {
    version.loaders.iter().any(|loader| loader == "forge")
        && version.game_versions.contains(&selection.minecraft)
}

fn project_versions(
    client: &Client,
    selection: &Selection,
    project: &str,
) -> Result<Vec<Version>, String> {
    let mut listed: Vec<Version> = get(
        client,
        &format!("project/{project}/version"),
        &[
            ("loaders", "[\"forge\"]".into()),
            (
                "game_versions",
                serde_json::json!([selection.minecraft]).to_string(),
            ),
        ],
    )?;
    listed.retain(|version| {
        version.project_id == project
            && valid_id(&version.id).is_ok()
            && matches_selection(version, selection)
    });
    Ok(listed)
}

fn safe_file(file: &Download) -> bool {
    crate::curseforge::safe_mod_file_name(&file.filename)
        && file.filename.is_ascii()
        && file
            .filename
            .split('.')
            .next()
            .is_some_and(|stem| !stem.is_empty() && !stem.ends_with(' '))
        && !file.filename.contains(['<', '>', '"', '|', '?', '*', '~'])
        && approved_modrinth_url(&file.url)
        && file.size > 0
        && file.size <= MAX_FILE
        && file.hashes.sha512.len() == 128
        && file
            .hashes
            .sha512
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
}

struct Resolution<'a> {
    selection: &'a Selection,
    visiting: HashSet<String>,
    selected: HashMap<String, String>,
    filenames: HashSet<String>,
    incompatible: Vec<(Option<String>, Option<String>)>,
    mods: Vec<PlannedMod>,
    bytes: u64,
}

impl<'a> Resolution<'a> {
    fn new(selection: &'a Selection) -> Self {
        Self {
            selection,
            visiting: HashSet::new(),
            selected: HashMap::new(),
            filenames: HashSet::new(),
            incompatible: Vec::new(),
            mods: Vec::new(),
            bytes: 0,
        }
    }

    fn visit(
        &mut self,
        project: Option<&str>,
        version_id: Option<&str>,
        fetch: &impl Fn(Option<&str>, Option<&str>) -> Result<Version, String>,
    ) -> Result<(), String> {
        if let Some(project) = project {
            valid_id(project)?;
            if self.visiting.contains(project) {
                return Err(format!("Required dependency cycle at {project}"));
            }
            if let Some(selected) = self.selected.get(project) {
                if version_id.is_none_or(|id| id == selected) {
                    return Ok(());
                }
                return Err(format!("Conflicting required versions for {project}"));
            }
        }
        if let Some(id) = version_id {
            valid_id(id)?;
        }
        if self.selected.len() >= MAX_MODS {
            return Err("Required dependency count exceeds limit".into());
        }
        let version = fetch(project, version_id)?;
        valid_id(&version.id)?;
        valid_id(&version.project_id)?;
        if !matches_selection(&version, self.selection)
            || project.is_some_and(|id| id != version.project_id)
            || version_id.is_some_and(|id| id != version.id)
        {
            return Err("Modrinth version does not match the exact selection".into());
        }
        if self.visiting.contains(&version.project_id) {
            return Err(format!(
                "Required dependency cycle at {}",
                version.project_id
            ));
        }
        if let Some(selected) = self.selected.get(&version.project_id) {
            return if selected == &version.id {
                Ok(())
            } else {
                Err(format!(
                    "Conflicting required versions for {}",
                    version.project_id
                ))
            };
        }
        let mut primary = version.files.iter().filter(|file| file.primary);
        let file = primary.next().or(match version.files.as_slice() {
            [only] => Some(only),
            _ => None,
        });
        let file = file
            .filter(|file| safe_file(file) && primary.next().is_none())
            .ok_or_else(|| format!("Version {} has no unambiguous trusted JAR", version.id))?;
        if !self.filenames.insert(file.filename.to_ascii_lowercase()) {
            return Err(format!("Mod filename collision at {}", file.filename));
        }
        self.bytes += file.size;
        if self.bytes > MAX_TOTAL || version.dependencies.len() > MAX_MODS {
            return Err("Mod plan exceeds download or dependency limit".into());
        }
        self.visiting.insert(version.project_id.clone());
        self.selected
            .insert(version.project_id.clone(), version.id.clone());
        for dependency in &version.dependencies {
            match dependency.dependency_type.as_str() {
                "required" | "incompatible" => {
                    if dependency.project_id.is_none() && dependency.version_id.is_none() {
                        return Err(format!(
                            "Unidentified {} dependency in {}",
                            dependency.dependency_type, version.id
                        ));
                    }
                    if dependency.dependency_type == "required" {
                        self.visit(
                            dependency.project_id.as_deref(),
                            dependency.version_id.as_deref(),
                            fetch,
                        )?;
                    } else {
                        self.incompatible
                            .push((dependency.project_id.clone(), dependency.version_id.clone()));
                    }
                }
                "optional" | "embedded" => {}
                _ => return Err("Unrecognized Modrinth dependency type".into()),
            }
        }
        self.visiting.remove(&version.project_id);
        self.mods.push(PlannedMod {
            project_id: version.project_id,
            version_id: version.id,
            version_number: version.version_number,
            version_type: version.version_type,
            file: file.clone(),
        });
        Ok(())
    }

    fn finish(self) -> Result<InstallPlan, String> {
        for (project, version) in self.incompatible {
            if let Some(conflict) = self.mods.iter().find(|item| {
                project.as_ref().is_none_or(|id| id == &item.project_id)
                    && version.as_ref().is_none_or(|id| id == &item.version_id)
            }) {
                return Err(format!(
                    "Declared incompatibility with {} ({})",
                    conflict.project_id, conflict.version_id
                ));
            }
        }
        Ok(InstallPlan(ReceiptInventory {
            selection: self.selection.clone(),
            mods: self.mods,
        }))
    }
}

pub fn resolve(selection: &Selection, project: &str, version: &str) -> Result<InstallPlan, String> {
    selection.validate()?;
    let client = api_client()?;
    let mut resolution = Resolution::new(selection);
    resolution.visit(Some(project), Some(version), &|project, version| {
        let selected: Version = if let Some(id) = version {
            get(&client, &format!("version/{id}"), &[])?
        } else {
            let project = project.ok_or("Required Modrinth project missing")?;
            project_versions(&client, selection, project)?
                .into_iter()
                .find(|version| version.version_type == "release")
                .ok_or_else(|| {
                    format!("No exact compatible release for required project {project}")
                })?
        };
        valid_id(&selected.project_id)?;
        check_project(&client, &selected.project_id)?;
        Ok(selected)
    })?;
    resolution.finish()
}

/// Verified downloads live in a fresh disposable sibling of the eventual
/// instance. Any download failure drops the entire stage.
pub fn stage(plan: &InstallPlan, parent: &Path) -> Result<tempfile::TempDir, String> {
    if !parent.is_absolute() {
        return Err("Modrinth staging requires an absolute private parent".into());
    }
    for part in parent.ancestors() {
        let metadata = fs::symlink_metadata(part).map_err(|e| e.to_string())?;
        if !metadata.is_dir() || is_link(&metadata) {
            return Err("Modrinth staging parent is linked or is not a directory".into());
        }
    }
    let client = api_client()?;
    stage_with(plan, parent, |file| {
        let response = client
            .get(&file.url)
            .send()
            .map_err(|_| "Cannot reach Modrinth CDN")?;
        if !response.status().is_success() {
            return Err(format!("Modrinth CDN returned HTTP {}", response.status()));
        }
        Ok(response)
    })
}

fn stage_with<R: Read>(
    plan: &InstallPlan,
    parent: &Path,
    download: impl Fn(&Download) -> Result<R, String>,
) -> Result<tempfile::TempDir, String> {
    let stage = tempfile::Builder::new()
        .prefix("modrinth-stage-")
        .tempdir_in(parent)
        .map_err(|e| e.to_string())?;
    let mods = stage.path().join("mods");
    fs::create_dir(&mods).map_err(|e| e.to_string())?;
    for item in &plan.0.mods {
        let file = &item.file;
        if !safe_file(file) {
            return Err("Untrusted Modrinth download metadata".into());
        }
        let mut output = File::options()
            .write(true)
            .create_new(true)
            .open(mods.join(&file.filename))
            .map_err(|e| e.to_string())?;
        stage_copy(
            download(file)?,
            &mut output,
            file.size,
            &file.hashes.sha512,
            None,
            &AtomicBool::new(false),
        )
        .map_err(|e| format!("{}: {e}", file.filename))?;
    }
    Ok(stage)
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub(crate) fn verify_inventory(root: &Path, plan: &ReceiptInventory) -> Result<(), String> {
    use sha2::Sha512;

    let expected: HashMap<_, _> = plan
        .mods
        .iter()
        .map(|item| (&item.file.filename, &item.file))
        .collect();
    if expected.is_empty() || expected.len() != plan.mods.len() {
        return Err("Invalid Modrinth inventory".into());
    }
    let mods = root.join("mods");
    if !fs::symlink_metadata(&mods).is_ok_and(|meta| meta.is_dir() && !is_link(&meta)) {
        return Err("Modrinth mods directory missing or linked".into());
    }
    let mut count = 0;
    for entry in fs::read_dir(mods).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "Invalid mod filename")?;
        let file = expected
            .get(&name)
            .filter(|file| safe_file(file))
            .ok_or_else(|| format!("Unexpected mod {name}"))?;
        let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
        if !metadata.is_file() || is_link(&metadata) || metadata.len() != file.size {
            return Err(format!("Invalid mod file or size for {name}"));
        }
        let input = File::open(entry.path()).map_err(|e| e.to_string())?;
        let mut hash = Sha512::new();
        let bytes =
            std::io::copy(&mut input.take(file.size + 1), &mut hash).map_err(|e| e.to_string())?;
        if bytes != file.size
            || !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&file.hashes.sha512)
        {
            return Err(format!("SHA-512 or size mismatch for {name}"));
        }
        count += 1;
    }
    if count != expected.len() {
        return Err("Missing Modrinth mod in instance".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Sha512;

    fn selection() -> Selection {
        Selection {
            minecraft: "1.20.1".into(),
            forge: "47.4.0".into(),
        }
    }

    fn version(project: &str, id: &str, dependencies: Vec<Dependency>) -> Version {
        Version {
            id: id.into(),
            project_id: project.into(),
            version_number: "1.0".into(),
            version_type: "release".into(),
            loaders: vec!["forge".into()],
            game_versions: vec!["1.20.1".into()],
            files: vec![Download {
                filename: format!("{project}.jar"),
                url: "https://cdn.modrinth.com/data/fixture.jar".into(),
                size: 3,
                hashes: Hashes {
                    sha512: format!("{:x}", Sha512::digest(b"jar")),
                },
                primary: true,
            }],
            dependencies,
        }
    }

    fn dependency(project_id: Option<&str>, version_id: Option<&str>, kind: &str) -> Dependency {
        Dependency {
            project_id: project_id.map(str::to_owned),
            version_id: version_id.map(str::to_owned),
            dependency_type: kind.into(),
        }
    }

    fn plan() -> InstallPlan {
        let selected = selection();
        let mut resolution = Resolution::new(&selected);
        resolution
            .visit(
                Some("root"),
                Some("rootV"),
                &|project, id| match (project, id) {
                    (Some("root"), Some("rootV")) => Ok(version(
                        "root",
                        "rootV",
                        vec![dependency(None, Some("depV"), "required")],
                    )),
                    (None, Some("depV")) => Ok(version("dep", "depV", vec![])),
                    _ => Err("unexpected request".into()),
                },
            )
            .unwrap();
        resolution.finish().unwrap()
    }

    #[test]
    fn rejects_minecraft_loader_version_and_unreviewed_forge_mismatches() {
        let selected = selection();
        assert!(selected.validate().is_ok());
        assert!(Selection {
            forge: "47.4.1".into(),
            ..selected.clone()
        }
        .validate()
        .is_err());
        for (minecraft, loader, id) in [
            ("1.20.2", "forge", "rootV"),
            ("1.20.1", "neoforge", "rootV"),
            ("1.20.1", "forge", "otherV"),
        ] {
            let mut resolution = Resolution::new(&selected);
            let error = resolution
                .visit(Some("root"), Some("rootV"), &|_, _| {
                    let mut wrong = version("root", id, vec![]);
                    wrong.game_versions = vec![minecraft.into()];
                    wrong.loaders = vec![loader.into()];
                    Ok(wrong)
                })
                .unwrap_err();
            assert!(error.contains("exact selection"));
        }
    }

    #[test]
    fn detects_version_only_dependency_cycle() {
        let selected = selection();
        let mut resolution = Resolution::new(&selected);
        let error = resolution
            .visit(Some("root"), Some("rootV"), &|_, id| match id {
                Some("rootV") => Ok(version(
                    "root",
                    "rootV",
                    vec![dependency(None, Some("depV"), "required")],
                )),
                Some("depV") => Ok(version(
                    "dep",
                    "depV",
                    vec![dependency(None, Some("rootV"), "required")],
                )),
                _ => Err("unexpected request".into()),
            })
            .unwrap_err();
        assert!(error.contains("cycle"));
    }

    #[test]
    fn rejects_pinned_version_conflicts_and_incompatible_dependencies() {
        let selected = selection();
        let mut resolution = Resolution::new(&selected);
        let error = resolution
            .visit(Some("root"), Some("rootV"), &|_, id| match id {
                Some("rootV") => Ok(version(
                    "root",
                    "rootV",
                    vec![
                        dependency(Some("dep"), Some("depV"), "required"),
                        dependency(Some("dep"), Some("otherV"), "required"),
                    ],
                )),
                Some("depV") => Ok(version("dep", "depV", vec![])),
                _ => Err("unexpected request".into()),
            })
            .unwrap_err();
        assert!(error.contains("Conflicting required versions"));

        let mut resolution = Resolution::new(&selected);
        resolution
            .visit(Some("root"), Some("rootV"), &|_, id| match id {
                Some("rootV") => Ok(version(
                    "root",
                    "rootV",
                    vec![
                        dependency(Some("dep"), Some("depV"), "required"),
                        dependency(None, Some("depV"), "incompatible"),
                    ],
                )),
                Some("depV") => Ok(version("dep", "depV", vec![])),
                _ => Err("unexpected request".into()),
            })
            .unwrap();
        assert!(resolution
            .finish()
            .unwrap_err()
            .contains("Declared incompatibility"));
    }

    #[test]
    fn rejects_malicious_paths_and_untrusted_cdn() {
        for name in [
            "../evil.jar",
            "mods/evil.jar",
            "C:\\evil.jar",
            "CON.jar",
            "CON .jar",
            "file:ads.jar",
            "evil?.jar",
            "EVIL~1.jar",
            "COM¹.jar",
        ] {
            let mut file = version("test", "testV", vec![]).files.remove(0);
            file.filename = name.into();
            assert!(!safe_file(&file), "{name}");
        }
        let mut file = version("test", "testV", vec![]).files.remove(0);
        file.url = "https://cdn.modrinth.com.example.invalid/test.jar".into();
        assert!(!safe_file(&file));
    }

    #[test]
    fn rolls_back_all_staged_files_on_hash_or_size_error_and_keeps_world() {
        let parent = tempfile::tempdir().unwrap();
        let existing = parent.path().join("existing");
        fs::create_dir_all(existing.join("saves")).unwrap();
        let world = existing.join("saves/level.dat");
        fs::write(&world, b"world").unwrap();
        assert_eq!(plan().0.mods[0].file.filename, "dep.jar");
        for bad in [&b"bad"[..], &b"oversized"[..], &b"x"[..]] {
            let result = stage_with(&plan(), parent.path(), |file| {
                Ok(if file.filename == "dep.jar" {
                    &b"jar"[..]
                } else {
                    bad
                })
            });
            assert!(result.unwrap_err().contains("root.jar"));
            assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
            assert_eq!(fs::read(&world).unwrap(), b"world");
        }
    }

    #[test]
    fn rehashes_exact_plan_and_detects_extra_missing_or_tampered_mods() {
        let parent = tempfile::tempdir().unwrap();
        let plan = plan();
        let stage = stage_with(&plan, parent.path(), |_| Ok(&b"jar"[..])).unwrap();
        verify_inventory(stage.path(), plan.inventory()).unwrap();
        let extra = stage.path().join("mods/extra.jar");
        fs::write(&extra, b"jar").unwrap();
        assert!(verify_inventory(stage.path(), plan.inventory()).is_err());
        fs::remove_file(extra).unwrap();
        let root = stage.path().join("mods/root.jar");
        fs::write(&root, b"bad").unwrap();
        assert!(verify_inventory(stage.path(), plan.inventory())
            .unwrap_err()
            .contains("SHA-512"));
        fs::remove_file(root).unwrap();
        assert!(verify_inventory(stage.path(), plan.inventory()).is_err());
    }
}
