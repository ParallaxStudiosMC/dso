use pumpkin_plugin_api::{
    Context, Plugin, PluginMetadata, Screen, Server, TextComponent,
    command_wit::{
        Arg, ArgumentType, Command, CommandError, CommandNode, CommandSender, ConsumedArgs,
        StringType,
    },
    commands::CommandHandler,
    events::{
        EventHandler, EventRef, InventoryClickEvent, InventoryCloseEvent, InventoryDragEvent,
        PlayerDropItemEvent, PlayerInteractEvent, PlayerJoinEvent, PlayerLeaveEvent,
    },
    events_wit::{EventPriority, InteractAction},
    gui::Gui,
    host::{
        common::{ClickType, Hand, NbtTag, NbtTree},
        permission::{Permission, PermissionDefault},
        player::Player,
        uuid::Uuid as PlayerId,
    },
    item_stack::ItemStack,
    register_plugin, scheduler,
};
use shared_proto::menu::{CHANNEL, LOBBY, MenuEntry, NavigatorConfig};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

const MARKER: &str = "parallax_dso";
const COMPASS: &str = "navigator_compass";
const PERMISSION: &str = "pumpkin-dso-navigator:command.dsojoin";

struct Navigator {
    task_id: Mutex<Option<u32>>,
}

struct Menu {
    title: String,
    compass_name: String,
    compass_slot: u8,
    screen: Screen,
    entries: BTreeMap<u8, (String, MenuEntry)>,
    open: Mutex<HashSet<Uuid>>,
    repairing: AtomicBool,
}

#[derive(Clone)]
struct Handler(Arc<Menu>);

impl Plugin for Navigator {
    fn new() -> Self {
        Self {
            task_id: Mutex::new(None),
        }
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "pumpkin-dso-navigator".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            authors: vec!["Parallax Network".into()],
            description: "Lobby compass and Parallax Network transfer commands".into(),
            dependencies: vec![],
            permissions: vec![],
        }
    }

    async fn on_load(&self, context: Context) -> pumpkin_plugin_api::Result<()> {
        let child_config = Path::new("plugins/dso-menu.toml");
        let managed_game = child_config.is_file();
        let path = if managed_game {
            child_config.to_owned()
        } else {
            env::var_os("PARALLAX_DSO_CONFIG")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("plugins/dso-config.toml"))
        };
        let config: NavigatorConfig = toml::from_str(
            &fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?,
        )
        .map_err(|error| format!("{}: {error}", path.display()))?;
        let entries = config.layout()?;
        let screen = match config.menu.rows {
            1 => Screen::Generic9x1,
            2 => Screen::Generic9x2,
            3 => Screen::Generic9x3,
            4 => Screen::Generic9x4,
            5 => Screen::Generic9x5,
            6 => Screen::Generic9x6,
            _ => return Err("invalid navigator row count".into()),
        };
        let menu = Arc::new(Menu {
            title: config.menu.title,
            compass_name: config.menu.compass_name,
            compass_slot: config.menu.compass_slot - 1,
            screen,
            entries,
            open: Mutex::default(),
            repairing: AtomicBool::new(false),
        });
        let handler = Handler(menu.clone());
        context.register_permission(&Permission {
            node: PERMISSION.into(),
            description: "Request a game or lobby transfer through Velocity.".into(),
            default: PermissionDefault::Allow,
            children: vec![],
        })?;
        let command = Command::new(&["dsojoin".into()], "Join a minigame or the lobby.");
        let target =
            CommandNode::argument("destination", &ArgumentType::String(StringType::SingleWord))
                .execute(handler.clone());
        context
            .register_command(command.then(target), PERMISSION.into())
            .await;
        if managed_game || !config.menu.enabled {
            context.register_event_handler::<PlayerJoinEvent, _>(
                RemoveOldCompass,
                EventPriority::Normal,
                false,
            );
            return Ok(());
        }

        context.register_event_handler::<PlayerInteractEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<InventoryClickEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<InventoryDragEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<PlayerDropItemEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<InventoryCloseEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<PlayerLeaveEvent, _>(handler, EventPriority::Normal, true);
        let task = scheduler::schedule_repeating_task(1, 10, move |server| {
            let menu = menu.clone();
            async move {
                if menu.repairing.swap(true, Ordering::AcqRel) {
                    return;
                }
                let _reset = Reset(&menu.repairing);
                for player in server.get_all_players() {
                    if player.as_java().is_some() {
                        menu.repair_compass(&player).await;
                    }
                }
            }
        });
        *self
            .task_id
            .lock()
            .map_err(|_| "Navigator task lock failed")? = Some(task);
        Ok(())
    }

    async fn on_unload(&self, _context: Context) -> pumpkin_plugin_api::Result<()> {
        if let Some(task) = self
            .task_id
            .lock()
            .map_err(|_| "Navigator task lock failed")?
            .take()
        {
            scheduler::cancel_task(task);
        }
        Ok(())
    }
}

struct RemoveOldCompass;

impl EventHandler<PlayerJoinEvent> for RemoveOldCompass {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerJoinEvent>) {
        let Ok(join) = event.get() else { return };
        for slot in 0..36 {
            if is_compass(join.player.get_inventory_item(slot).as_ref()).await {
                join.player.set_inventory_item(slot, None).await;
            }
        }
        if is_compass(join.player.get_item_in_hand(Hand::Left).as_ref()).await {
            join.player.set_item_in_hand(Hand::Left, None).await;
        }
    }
}

struct Reset<'a>(&'a AtomicBool);

fn formatted(text: &str) -> TextComponent {
    TextComponent::from_legacy_string_with_code(text, '&')
}

impl Drop for Reset<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Menu {
    fn is_open(&self, player: &Player) -> bool {
        self.open
            .lock()
            .is_ok_and(|open| open.contains(&uuid(player)))
    }

    fn closed(&self, player: &Player) {
        if let Ok(mut open) = self.open.lock() {
            open.remove(&uuid(player));
        }
    }

    async fn open_for(&self, player: &Player) {
        if self.is_open(player) {
            return;
        }
        let gui = Gui::new(self.screen, formatted(&self.title));
        gui.set_allow_grab_items(false).await;
        gui.set_allow_put_items(false).await;
        for (&slot, (_, entry)) in &self.entries {
            let item = ItemStack::new(&entry.icon, 1);
            item.set_custom_name(Some(formatted(&entry.label))).await;
            gui.set_item(slot.into(), item).await;
        }
        player.close_inventory().await;
        if let Ok(mut open) = self.open.lock() {
            open.insert(uuid(player));
        }
        player.open_gui(gui).await;
    }

    async fn repair_compass(&self, player: &Player) {
        let occupied = player.get_inventory_item(self.compass_slot);
        if let Some(item) = occupied.as_ref()
            && is_compass(Some(item)).await
        {
            if !item
                .get_custom_name()
                .await
                .is_some_and(|name| name.to_json() == formatted(&self.compass_name).to_json())
            {
                item.set_custom_name(Some(formatted(&self.compass_name)))
                    .await;
                player.set_inventory_item(self.compass_slot, occupied).await;
            }
            return;
        }
        // Swap with a previously moved navigator before looking for an empty slot.
        let off_hand = player.get_item_in_hand(Hand::Left);
        if is_compass(off_hand.as_ref()).await {
            player.set_item_in_hand(Hand::Left, occupied).await;
            player.set_inventory_item(self.compass_slot, off_hand).await;
            return;
        }
        let mut available = None;
        for slot in (9..36)
            .chain(0..9)
            .filter(|&slot| slot != self.compass_slot)
        {
            let item = player.get_inventory_item(slot);
            if is_compass(item.as_ref()).await {
                player.set_inventory_item(slot, occupied).await;
                player.set_inventory_item(self.compass_slot, item).await;
                return;
            }
            if item.is_none() && available.is_none() {
                available = Some(slot);
            }
        }
        if let Some(item) = occupied {
            let Some(slot) = available else { return };
            player.set_inventory_item(slot, Some(item)).await;
        }
        let compass = ItemStack::new("minecraft:compass", 1);
        compass
            .set_custom_name(Some(formatted(&self.compass_name)))
            .await;
        compass
            .set_custom_data(
                MARKER.into(),
                COMPASS.into(),
                NbtTree {
                    root: 0,
                    tags: vec![NbtTag::Byte(1)],
                },
            )
            .await;
        player
            .set_inventory_item(self.compass_slot, Some(compass))
            .await;
    }
}

impl CommandHandler for Handler {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let player = sender
            .as_player()
            .ok_or_else(|| command_error("Run /dsojoin as a player."))?;
        let Arg::Simple(destination) = args.get_value("destination") else {
            return Err(command_error("Usage: /dsojoin <gamemode|lobby>"));
        };
        if destination != LOBBY && !self.0.entries.values().any(|(id, _)| *id == destination) {
            return Err(command_error("Unknown gamemode."));
        }
        if send_destination(&player, &destination).await {
            Ok(1)
        } else {
            Err(command_error("This menu requires a Java client."))
        }
    }
}

impl EventHandler<PlayerInteractEvent> for Handler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerInteractEvent>) {
        let Ok(mut interaction) = event.get() else {
            return;
        };
        if interaction.cancelled
            || interaction.hand != Hand::Right
            || !matches!(
                interaction.action,
                InteractAction::RightClickAir | InteractAction::RightClickBlock
            )
            || interaction.player.get_selected_slot() != self.0.compass_slot
            || !is_compass(interaction.player.get_item_in_hand(Hand::Right).as_ref()).await
        {
            return;
        }
        let id = player_id(&interaction.player);
        interaction.cancelled = true;
        if event.set(interaction).is_ok() {
            let menu = self.0.clone();
            scheduler::schedule_delayed_task(1, move |server| async move {
                if let Some(player) = server.get_player_by_uuid(id) {
                    menu.open_for(&player).await;
                }
            });
        }
    }
}

impl EventHandler<InventoryClickEvent> for Handler {
    async fn handle(&self, server: Server, event: EventRef<'_, InventoryClickEvent>) {
        let Ok(mut click) = event.get() else { return };
        if click.window_type == Some(self.0.screen) && self.0.is_open(&click.player) {
            let id = player_id(&click.player);
            let pick = matches!(click.click_type, ClickType::Left | ClickType::Right)
                && !click.cancelled
                && click.clicked_item.is_some();
            let slot = u8::try_from(click.raw_slot).ok();
            click.cancelled = true;
            if event.set(click).is_ok()
                && pick
                && let Some((destination, _)) = slot.and_then(|slot| self.0.entries.get(&slot))
                && let Some(player) = server.get_player_by_uuid(id)
            {
                send_destination(&player, destination).await;
            }
        } else if is_compass(click.clicked_item.as_ref()).await
            || (click.hotbar_button == i32::from(self.0.compass_slot)
                && is_compass(
                    click
                        .player
                        .get_inventory_item(self.0.compass_slot)
                        .as_ref(),
                )
                .await)
        {
            click.cancelled = true;
            let _ = event.set(click);
        }
    }
}

impl EventHandler<InventoryDragEvent> for Handler {
    async fn handle(&self, _server: Server, event: EventRef<'_, InventoryDragEvent>) {
        if let Ok(mut drag) = event.get()
            && self.0.is_open(&drag.player)
        {
            drag.cancelled = true;
            let _ = event.set(drag);
        }
    }
}

impl EventHandler<PlayerDropItemEvent> for Handler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerDropItemEvent>) {
        if let Ok(mut drop) = event.get()
            && is_compass(drop.player.get_item_in_hand(Hand::Right).as_ref()).await
        {
            drop.cancelled = true;
            let _ = event.set(drop);
        }
    }
}

impl EventHandler<InventoryCloseEvent> for Handler {
    async fn handle(&self, _server: Server, event: EventRef<'_, InventoryCloseEvent>) {
        if let Ok(close) = event.get() {
            self.0.closed(&close.player);
        }
    }
}

impl EventHandler<PlayerLeaveEvent> for Handler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerLeaveEvent>) {
        if let Ok(leave) = event.get() {
            self.0.closed(&leave.player);
        }
    }
}

async fn send_destination(player: &Player, destination: &str) -> bool {
    if let Some(java) = player.as_java() {
        java.send_custom_payload(CHANNEL.into(), destination.as_bytes().to_vec())
            .await;
        true
    } else {
        false
    }
}

async fn is_compass(item: Option<&ItemStack>) -> bool {
    if let Some(item) = item {
        item.has_custom_data(MARKER.into(), COMPASS.into()).await
    } else {
        false
    }
}

fn command_error(text: &str) -> CommandError {
    CommandError::CommandFailed(TextComponent::text(text))
}

fn player_id(player: &Player) -> PlayerId {
    player.get_id()
}

fn uuid(player: &Player) -> Uuid {
    let id = player_id(player);
    Uuid::from_u64_pair(id.high, id.low)
}

register_plugin!(Navigator);
