use std::collections::HashMap;
use std::sync::Arc;

use dashmap::DashMap;

use crate::admission::{AdmissionController, Reservation};
use crate::runtime::RuntimeAdapter;

#[allow(dead_code)]
pub struct Sandbox {
    pub id: String,
    pub template_id: String,
    pub cpu_millicores: u32,
    pub memory_mb: u64,
    pub status: String,
    pub exit_code: Option<i32>,
    pub env: HashMap<String, String>,
    // The reservation is held for the sandbox's lifetime so admission
    // accounts for running sandboxes, not just in-flight creates.
    pub reservation: Option<Reservation>,
}

pub struct AppState {
    pub node_id: String,
    pub listen_address: String,
    pub templates: Vec<String>,
    pub sandboxes: DashMap<String, Sandbox>,
    pub admission: Arc<AdmissionController>,
    pub runtime: Arc<dyn RuntimeAdapter>,
}
