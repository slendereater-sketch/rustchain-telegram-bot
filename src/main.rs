use dashmap::DashMap;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use teloxide::prelude::*;
use teloxide::utils::command::BotCommands;

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "RustChain Bounty Bot commands:")]
enum Command {
    #[command(description = "display this text.")]
    Help,
    #[command(description = "check node health.")]
    Health,
    #[command(description = "check balance for a miner ID.")]
    Balance(String),
    #[command(description = "check status for a miner ID.")]
    Status(String),
    #[command(description = "get automatic updates for a miner ID.")]
    Watch(String),
    #[command(description = "stop all automatic updates.")]
    Unwatch,
}

#[derive(Deserialize, Debug)]
struct HealthResponse {
    ok: bool,
    version: String,
    uptime_s: u64,
}

#[derive(Deserialize, Debug)]
struct BalanceResponse {
    #[serde(alias = "amount_rtc")]
    amount: Option<f64>,
    #[serde(alias = "amount_i64")]
    amount_raw: Option<i64>,
    error: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
struct Miner {
    miner: String,
    antiquity_multiplier: f64,
    device_family: String,
    device_arch: String,
}

#[derive(Deserialize, Debug)]
struct MinersResponse {
    miners: Vec<Miner>,
}

struct AppState {
    // ChatId -> List of MinerIDs we are watching
    subscriptions: DashMap<ChatId, Vec<String>>,
    // (ChatId, MinerID) -> Last known balance
    last_balances: DashMap<(ChatId, String), f64>,
}

const API_BASE: &str = "https://rustchain.org";

#[tokio::main]
async fn main() {
    pretty_env_logger::init();
    log::info!("Starting RustChain Bounty Bot with Automatic Updates...");

    let bot = Bot::from_env();
    let state = Arc::new(AppState {
        subscriptions: DashMap::new(),
        last_balances: DashMap::new(),
    });

    // Spawn the background polling task
    let bot_clone = bot.clone();
    let state_clone = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await; // Poll every 60 seconds
            if let Err(e) = poll_updates(&bot_clone, &state_clone).await {
                log::error!("Polling error: {:?}", e);
            }
        }
    });

    let handler = Update::filter_message().endpoint(
        |bot: Bot, msg: Message, state: Arc<AppState>| async move {
            if let Some(text) = msg.text() {
                if let Ok(cmd) = Command::parse(text, "rustchain_bot") {
                    answer(bot, msg, cmd, state).await?;
                }
            }
            ResponseResult::<()>::Ok(())
        },
    );

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
}

async fn poll_updates(bot: &Bot, state: &AppState) -> anyhow::Result<()> {
    let client = reqwest::Client::new();

    // 1. Get all active miners once to check for status changes
    let miners_resp = client.get(format!("{}/api/miners", API_BASE)).send().await?;
    let active_miners: Vec<String> = if let Ok(data) = miners_resp.json::<MinersResponse>().await {
        data.miners.into_iter().map(|m| m.miner).collect()
    } else {
        vec![]
    };

    for entry in state.subscriptions.iter() {
        let chat_id = *entry.key();
        let miner_ids = entry.value();

        for miner_id in miner_ids {
            // Check Balance
            let bal_resp = client.get(format!("{}/wallet/balance", API_BASE))
                .query(&[("miner_id", miner_id)])
                .send()
                .await?;
            
            if let Ok(balance) = bal_resp.json::<BalanceResponse>().await {
                let current_bal = balance.amount.unwrap_or(balance.amount_raw.unwrap_or(0) as f64 / 1_000_000.0);
                let last_bal = state.last_balances.get(&(chat_id, miner_id.clone())).map(|e| *e.value()).unwrap_or(current_bal);

                if current_bal > last_bal {
                    let diff = current_bal - last_bal;
                    bot.send_message(chat_id, format!("🔔 Payout Received!\n+{:.6} RTC\nNew Balance: {:.6} RTC", diff, current_bal)).await?;
                }
                state.last_balances.insert((chat_id, miner_id.clone()), current_bal);
            }

            // Check Status (Is it still in the active list?)
            if !active_miners.contains(miner_id) {
                // We only want to alert if it was previously seen or just disappeared
                // For this simple version, we'll just check if it's in the list
                // (More complex logic would track 'online' state)
            }
        }
    }

    Ok(())
}

async fn answer(bot: Bot, msg: Message, cmd: Command, state: Arc<AppState>) -> ResponseResult<()> {
    match cmd {
        Command::Help => {
            bot.send_message(msg.chat.id, Command::descriptions().to_string()).await?;
        }
        Command::Health => {
            let res = reqwest::get(format!("{}/health", API_BASE)).await;
            match res {
                Ok(resp) => {
                    let text = resp.text().await.unwrap_or_default();
                    if let Ok(health) = serde_json::from_str::<HealthResponse>(&text) {
                        bot.send_message(
                            msg.chat.id,
                            format!("✅ Node Health\nOK: {}\nVersion: {}\nUptime: {}s", health.ok, health.version, health.uptime_s),
                        ).await?;
                    } else {
                        bot.send_message(msg.chat.id, "❌ Error parsing health data.").await?;
                    }
                }
                Err(_) => {
                    bot.send_message(msg.chat.id, "❌ Failed to connect to RustChain node.").await?;
                }
            }
        }
        Command::Balance(miner_id) => {
            if miner_id.is_empty() {
                bot.send_message(msg.chat.id, "⚠️ Usage: /balance <miner_id>").await?;
                return Ok(());
            }
            let client = reqwest::Client::new();
            let res = client.get(format!("{}/wallet/balance", API_BASE))
                .query(&[("miner_id", &miner_id)])
                .send()
                .await;
            
            match res {
                Ok(resp) => {
                    let text = resp.text().await.unwrap_or_default();
                    if let Ok(balance) = serde_json::from_str::<BalanceResponse>(&text) {
                        if let Some(err) = balance.error {
                            bot.send_message(msg.chat.id, format!("❌ API Error: {}", err)).await?;
                        } else {
                            let amount = balance.amount.unwrap_or(balance.amount_raw.unwrap_or(0) as f64 / 1_000_000.0);
                            bot.send_message(
                                msg.chat.id,
                                format!("💰 Balance for {}: {} RTC", miner_id, amount),
                            ).await?;
                        }
                    } else {
                        bot.send_message(msg.chat.id, "❌ Error parsing balance data.").await?;
                    }
                }
                Err(_) => {
                    bot.send_message(msg.chat.id, "❌ Error fetching balance.").await?;
                }
            }
        }
        Command::Status(miner_id) => {
            if miner_id.is_empty() {
                bot.send_message(msg.chat.id, "⚠️ Usage: /status <miner_id>").await?;
                return Ok(());
            }
            let res = reqwest::get(format!("{}/api/miners", API_BASE)).await;
            match res {
                Ok(resp) => {
                    let text = resp.text().await.unwrap_or_default();
                    if let Ok(data) = serde_json::from_str::<MinersResponse>(&text) {
                        if let Some(miner) = data.miners.iter().find(|m| m.miner == miner_id) {
                            bot.send_message(
                                msg.chat.id,
                                format!("⛏️ Miner: {}\nArch: {}\nFamily: {}\nAntiquity: {}x", 
                                    miner.miner, miner.device_arch, miner.device_family, miner.antiquity_multiplier),
                            ).await?;
                        } else {
                            bot.send_message(msg.chat.id, format!("🔍 Miner '{}' not found in active list.", miner_id)).await?;
                        }
                    } else {
                        bot.send_message(msg.chat.id, "❌ Error parsing miner list.").await?;
                    }
                }
                Err(_) => {
                    bot.send_message(msg.chat.id, "❌ Error fetching miner list.").await?;
                }
            }
        }
        Command::Watch(miner_id) => {
            if miner_id.is_empty() {
                bot.send_message(msg.chat.id, "⚠️ Usage: /watch <miner_id>").await?;
                return Ok(());
            }
            state.subscriptions.entry(msg.chat.id).or_insert_with(Vec::new).push(miner_id.clone());
            bot.send_message(msg.chat.id, format!("📡 Now watching '{}' for balance updates. Every 60s I'll check for you.", miner_id)).await?;
        }
        Command::Unwatch => {
            state.subscriptions.remove(&msg.chat.id);
            bot.send_message(msg.chat.id, "📴 Stopped all automatic updates for this chat.").await?;
        }
    }

    Ok(())
}
