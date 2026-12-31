use crate::config::{BackendCapabilities, Health, InstanceSpec};
use crate::device::*;
use crate::error::Result;
use crate::instance::*;
use async_trait::async_trait;

/// The single high-level control-plane contract consumed by the MCP server,
/// CLI, dashboard, and tests. Implementations live in `aemu-runtime`.
///
/// Methods are intentionally coarse enough to be useful to an agent in one
/// call, and every mutation returns a typed result. Read-only calls are safe
/// to retry; UI injection calls are not automatically retried.
#[async_trait]
pub trait AgentControl: Send + Sync {
    // ---- Host / capability discovery -------------------------------------
    async fn health(&self) -> Result<Health>;
    async fn backend_capabilities(&self) -> Result<Vec<BackendCapabilities>>;

    // ---- Instance lifecycle ----------------------------------------------
    async fn list_instances(&self) -> Result<Vec<InstanceStatus>>;
    async fn get_instance(&self, id: &InstanceId) -> Result<InstanceStatus>;
    async fn create_instance(&self, spec: InstanceSpec) -> Result<InstanceStatus>;
    /// Starts an instance. `quick_boot = true` prefers the newest quick-boot
    /// snapshot when the backend supports it.
    async fn start_instance(&self, id: &InstanceId, quick_boot: bool) -> Result<StartResult>;
    async fn stop_instance(&self, id: &InstanceId, force: bool) -> Result<StopResult>;
    async fn delete_instance(&self, id: &InstanceId) -> Result<()>;

    // ---- Snapshots -------------------------------------------------------
    async fn snapshot_create(
        &self,
        id: &InstanceId,
        request: SnapshotCreateRequest,
    ) -> Result<SnapshotInfo>;
    async fn snapshot_list(&self, id: &InstanceId) -> Result<Vec<SnapshotInfo>>;
    async fn snapshot_restore(&self, id: &InstanceId, name: &str) -> Result<StartResult>;
    async fn snapshot_delete(&self, id: &InstanceId, name: &str) -> Result<()>;

    // ---- Device / app management -----------------------------------------
    async fn device_info(&self, id: &InstanceId) -> Result<DeviceInfo>;
    async fn install_apk(
        &self,
        id: &InstanceId,
        apk: ApkSource,
        options: InstallOptions,
    ) -> Result<InstallResult>;
    async fn uninstall_package(
        &self,
        id: &InstanceId,
        package: &str,
        keep_data: bool,
    ) -> Result<()>;
    async fn list_packages(&self, id: &InstanceId, third_party_only: bool)
    -> Result<Vec<AppInfo>>;
    async fn launch_app(
        &self,
        id: &InstanceId,
        package: &str,
        activity: Option<&str>,
        wait: bool,
    ) -> Result<AppLaunchResult>;
    async fn stop_app(&self, id: &InstanceId, package: &str) -> Result<()>;

    // ---- Observation -----------------------------------------------------
    async fn ui_hierarchy(&self, id: &InstanceId, compressed: bool) -> Result<UiHierarchy>;
    async fn screenshot(
        &self,
        id: &InstanceId,
        request: ScreenshotRequest,
    ) -> Result<Screenshot>;
    async fn read_logs(&self, id: &InstanceId, query: LogQuery) -> Result<LogResult>;
    async fn clear_logs(&self, id: &InstanceId) -> Result<()>;
    async fn observe_failures(
        &self,
        id: &InstanceId,
        since: Option<String>,
        clear: bool,
    ) -> Result<Vec<FailureEvent>>;
    /// Polls until a declarative condition holds or the timeout elapses.
    /// A timeout returns `WaitResult { satisfied: false, .. }`, not an error,
    /// unless the instance is unavailable.
    async fn wait_for(&self, id: &InstanceId, request: WaitRequest) -> Result<WaitResult>;
    async fn metrics(&self, id: &InstanceId) -> Result<InstanceMetrics>;

    // ---- Input injection -------------------------------------------------
    async fn tap(&self, id: &InstanceId, request: TapRequest) -> Result<()>;
    async fn swipe(&self, id: &InstanceId, request: SwipeRequest) -> Result<()>;
    async fn long_press(&self, id: &InstanceId, request: LongPressRequest) -> Result<()>;
    async fn drag(&self, id: &InstanceId, request: DragRequest) -> Result<()>;
    async fn type_text(&self, id: &InstanceId, request: TypeTextRequest) -> Result<()>;
    async fn key_event(&self, id: &InstanceId, request: KeyRequest) -> Result<()>;
    async fn multi_touch(&self, id: &InstanceId, request: MultiTouchRequest) -> Result<()>;

    // ---- Shell & files ---------------------------------------------------
    async fn shell(&self, id: &InstanceId, request: ShellRequest) -> Result<ShellResult>;
    async fn push_file(&self, id: &InstanceId, request: PushFileRequest) -> Result<FileInfo>;
    async fn pull_file(&self, id: &InstanceId, request: PullFileRequest) -> Result<FileContent>;

    // ---- Sensors & environment ------------------------------------------
    async fn set_location(&self, id: &InstanceId, location: Location) -> Result<()>;
    async fn set_sensor(&self, id: &InstanceId, sensor: SensorOverride) -> Result<()>;
    async fn set_battery(&self, id: &InstanceId, state: BatteryState) -> Result<()>;
    async fn set_network(&self, id: &InstanceId, conditions: NetworkConditions) -> Result<()>;
    async fn reset_network(&self, id: &InstanceId) -> Result<()>;
}
