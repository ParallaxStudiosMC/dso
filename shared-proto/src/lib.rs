#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstanceState {
    Sleeping,
    Waking,
    Running,
    Draining,
    Stopping,
}

#[derive(Debug)]
pub struct InstanceStatus {
    pub id: String,
    pub state: InstanceState,
    pub player_count: Option<u32>,
}
pub mod menu;
