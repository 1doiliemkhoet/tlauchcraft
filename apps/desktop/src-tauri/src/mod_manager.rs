use serde::Serialize;
use tl_pack::mod_manager::{InstallPlan, Selection, VersionChoice};

#[derive(Default)]
pub struct ReviewState {
    #[cfg(windows)]
    plan: std::sync::Mutex<Option<ReviewedPlan>>,
}

#[cfg(windows)]
struct ReviewedPlan {
    id: uuid::Uuid,
    plan: InstallPlan,
}

#[derive(Serialize)]
pub struct PlanView {
    id: String,
    plan: InstallPlan,
}

#[derive(Serialize)]
pub struct InstallResult {
    instance: tl_core::GameInstance,
    java_warning: Option<String>,
}

#[tauri::command]
pub async fn mod_manager_versions(
    selection: Selection,
    project_id: String,
) -> Result<Vec<VersionChoice>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        tl_pack::mod_manager::versions(&selection, &project_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn mod_manager_plan(
    state: tauri::State<'_, ReviewState>,
    selection: Selection,
    project_id: String,
    version_id: String,
) -> Result<PlanView, String> {
    #[cfg(not(windows))]
    {
        let _ = (state, selection, project_id, version_id);
        Err("Modrinth instance publication requires Windows".into())
    }
    #[cfg(windows)]
    {
        let plan = tauri::async_runtime::spawn_blocking(move || {
            tl_pack::mod_manager::resolve(&selection, &project_id, &version_id)
        })
        .await
        .map_err(|e| e.to_string())??;
        let id = uuid::Uuid::new_v4();
        *state
            .plan
            .lock()
            .map_err(|_| "Modrinth plan lock unavailable")? = Some(ReviewedPlan {
            id,
            plan: plan.clone(),
        });
        Ok(PlanView {
            id: id.to_string(),
            plan,
        })
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallRequest {
    plan_id: String,
    display_name: String,
    profile_id: String,
    java_path: String,
    host_execution_consent: bool,
}

#[tauri::command]
pub async fn mod_manager_install(
    state: tauri::State<'_, ReviewState>,
    request: InstallRequest,
) -> Result<InstallResult, String> {
    if !request.host_execution_consent {
        return Err("Explicit approval required to run the official Forge installer".into());
    }
    #[cfg(not(windows))]
    {
        let _ = (
            state,
            request.plan_id,
            request.display_name,
            request.profile_id,
            request.java_path,
        );
        Err("Modrinth instance publication requires Windows".into())
    }
    #[cfg(windows)]
    {
        let id = uuid::Uuid::parse_str(&request.plan_id).map_err(|_| "Invalid Modrinth plan ID")?;
        let plan = {
            let mut current = state
                .plan
                .lock()
                .map_err(|_| "Modrinth plan lock unavailable")?;
            if current.as_ref().is_none_or(|plan| plan.id != id) {
                return Err("Plan is stale or already used. Review the install again.".into());
            }
            current.take().ok_or("Modrinth plan missing")?.plan
        };
        tauri::async_runtime::spawn_blocking(move || install(plan, id, request))
            .await
            .map_err(|e| e.to_string())?
    }
}

#[cfg(windows)]
fn install(
    plan: InstallPlan,
    operation: uuid::Uuid,
    request: InstallRequest,
) -> Result<InstallResult, String> {
    use std::{path::Path, sync::atomic::AtomicBool};
    use tl_core::{GameInstance, LoaderKind, LoaderSpec};
    use tl_storage::{default_data_dir, isolated_data_dir, ProfileStore};

    let profile_id =
        uuid::Uuid::parse_str(&request.profile_id).map_err(|_| "Invalid offline profile ID")?;
    if super::open_store()
        .and_then(|store| store.get_profile(profile_id))
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Err("Persisted offline profile missing".into());
    }
    let selection = plan.selection();
    GameInstance::new(
        request.display_name.clone(),
        selection.minecraft.clone(),
        LoaderSpec {
            kind: LoaderKind::Forge,
            version: Some(selection.forge.clone()),
        },
        profile_id,
    )
    .map_err(|e| e.to_string())?;
    let java_major =
        tl_pack::forge_official::required_forge_java_major(&selection.minecraft, &selection.forge)?;
    let java_path = super::java_settings::select_forge_java(&request.java_path, java_major)?;
    let base = default_data_dir().map_err(|e| e.to_string())?;
    let parent = isolated_data_dir(&base.join("instances")).map_err(|e| e.to_string())?;
    let stage = tl_pack::mod_manager::stage(&plan, &parent)?;
    let cancelled = AtomicBool::new(false);
    let prepared = tl_pack::forge_official::prepare_official_windows_1165(
        &plan.digest()?,
        &selection.minecraft,
        &selection.forge,
        &operation.to_string(),
        &base,
        Path::new(&java_path),
        request.host_execution_consent,
        &cancelled,
    )?;
    let instance = super::game_ops::finalize_modrinth_instance(
        request.display_name,
        profile_id,
        stage.path(),
        &plan,
        prepared.approved(),
        &cancelled,
    )?;
    let instance_id = instance.id.to_string();
    let java_warning = super::java_settings::read(&instance_id)
        .and_then(|settings| {
            super::java_settings::save(
                &instance_id,
                settings.xms_mb,
                settings.xmx_mb,
                java_path,
                settings.revision,
            )
        })
        .err();
    Ok(InstallResult {
        instance,
        java_warning,
    })
}
