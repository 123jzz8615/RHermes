//! 渠道分车道（key → lane）任务管理
//!
//! 设计目标（审查 B3/B10）：
//! - **同 key 串行**：同一会话 key 的消息由同一条 lane 任务按到达顺序处理；
//! - **异 key 并发**：不同用户/通道互不阻塞；
//! - **有界队列**：每 lane 的队列有容量上限，满了返回 [`DispatchOutcome::QueueFull`]，
//!   由调用方决定丢弃/提示（避免无限堆积内存）；
//! - **空闲回收**：lane 连续 `idle_timeout` 无消息则退出任务并从表中移除，
//!   下次来消息自动重建；
//! - **可取消当前回合**：每 lane 一个 `Notify`，`cancel(key)` 会打断正在执行的
//!   runner future（回合被 drop），队列中的后续消息不受影响。
//!
//! runner 是注入的闭包（`Fn(M) -> Future`），所以这里可脱离 Gateway 单独测试。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Notify, mpsc};

/// 派发结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// 已入队
    Sent,
    /// lane 队列已满（消息未入队）
    QueueFull,
    /// lane 已关闭，已重建并重新入队成功
    Recreated,
}

struct Lane<M> {
    tx: mpsc::Sender<M>,
    /// 取消当前回合的唤醒句柄（`cancel(key)` 使用；命令入口尚未接入）
    #[allow(dead_code)]
    cancel: Arc<Notify>,
}

/// key → lane 的任务表
pub struct LaneHub<M> {
    lanes: HashMap<String, Lane<M>>,
    capacity: usize,
    idle_timeout: Duration,
}

impl<M> LaneHub<M>
where
    M: Send + 'static,
{
    /// `capacity`：每条 lane 的队列容量；`idle_timeout`：空闲多久后回收 lane
    pub fn new(capacity: usize, idle_timeout: Duration) -> Self {
        Self {
            lanes: HashMap::new(),
            capacity: capacity.max(1),
            idle_timeout,
        }
    }

    /// 当前活跃 lane 数量（顺带清理已关闭的 lane；测试/诊断用）
    #[allow(dead_code)]
    pub fn lane_count(&mut self) -> usize {
        self.prune();
        self.lanes.len()
    }

    /// 移除已结束（接收端关闭）的 lane
    fn prune(&mut self) {
        self.lanes.retain(|_, lane| !lane.tx.is_closed());
    }

    /// 取消某个 key 当前正在执行的回合（不影响队列中的后续消息）
    ///
    /// 取消机制已就绪（lane 用 `select!` 监听 Notify，打断即 drop 当前回合 future）；
    /// 尚未绑定 `/cancel` 命令——避免与 `/stop`（知识库学习退出）语义混淆。
    #[allow(dead_code)]
    pub fn cancel(&self, key: &str) -> bool {
        if let Some(lane) = self.lanes.get(key) {
            lane.cancel.notify_waiters();
            return true;
        }
        false
    }

    /// 派发一条消息到 key 对应的 lane；lane 不存在/已关闭时自动重建
    pub fn dispatch<F, Fut>(&mut self, key: &str, msg: M, runner: F) -> DispatchOutcome
    where
        F: Fn(M) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = ()> + Send,
    {
        self.prune();

        let needs_lane = self
            .lanes
            .get(key)
            .map(|lane| lane.tx.is_closed())
            .unwrap_or(true);
        let mut recreated = false;
        if needs_lane {
            self.lanes
                .insert(key.to_string(), self.spawn_lane(key.to_string(), runner.clone()));
            recreated = true;
        }

        let lane = self.lanes.get(key).expect("刚插入");
        match lane.tx.try_send(msg) {
            Ok(()) => {
                if recreated {
                    DispatchOutcome::Recreated
                } else {
                    DispatchOutcome::Sent
                }
            }
            Err(mpsc::error::TrySendError::Full(_)) => DispatchOutcome::QueueFull,
            Err(mpsc::error::TrySendError::Closed(msg)) => {
                // 竞争：刚 prune 后 lane 又退出 → 重建一次再发
                let lane = self.spawn_lane(key.to_string(), runner);
                let outcome = match lane.tx.try_send(msg) {
                    Ok(()) => DispatchOutcome::Recreated,
                    Err(_) => DispatchOutcome::QueueFull,
                };
                self.lanes.insert(key.to_string(), lane);
                outcome
            }
        }
    }

    /// 建一条 lane 任务：串行消费队列；空闲超时或通道关闭即退出
    fn spawn_lane<F, Fut>(&self, key: String, runner: F) -> Lane<M>
    where
        F: Fn(M) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let (tx, mut rx) = mpsc::channel::<M>(self.capacity);
        let cancel = Arc::new(Notify::new());
        let idle_timeout = self.idle_timeout;
        let cancel_for_task = Arc::clone(&cancel);
        let key_for_task = key.clone();

        tokio::spawn(async move {
            loop {
                let received =
                    tokio::time::timeout(idle_timeout, rx.recv()).await;
                match received {
                    // 有消息：执行一个回合（可被 cancel 打断）
                    Ok(Some(msg)) => {
                        tokio::select! {
                            biased;
                            _ = cancel_for_task.notified() => {
                                tracing::warn!(
                                    "[Gateway] lane {key_for_task} 当前回合已被取消（队列继续）"
                                );
                            }
                            _ = runner(msg) => {}
                        }
                    }
                    // 所有发送端已关闭
                    Ok(None) => break,
                    // 空闲超时：回收该 lane
                    Err(_) => {
                        tracing::debug!(
                            "[Gateway] lane {key_for_task} 空闲 {:?}，回收",
                            idle_timeout
                        );
                        break;
                    }
                }
            }
        });

        Lane { tx, cancel }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc as test_mpsc;

    /// 同 key 串行：两条消息不会并发执行
    #[tokio::test]
    async fn test_same_key_is_serialized() {
        let hub = Arc::new(tokio::sync::Mutex::new(LaneHub::<String>::new(
            8,
            Duration::from_secs(5),
        )));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));

        let runner = {
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let order = Arc::clone(&order);
            move |msg: String| {
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                let order = Arc::clone(&order);
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(now, Ordering::SeqCst);
                    order.lock().unwrap().push(msg);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
        };

        {
            let mut hub = hub.lock().await;
            hub.dispatch("k", "one".into(), runner.clone());
            hub.dispatch("k", "two".into(), runner.clone());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(max_active.load(Ordering::SeqCst), 1, "同 key 不应并发");
        assert_eq!(
            order.lock().unwrap().as_slice(),
            &["one".to_string(), "two".to_string()],
            "应按到达顺序串行执行"
        );
        assert_eq!(hub.lock().await.lane_count(), 1);
    }

    /// 异 key 并发：两条慢消息总耗时接近一条
    #[tokio::test]
    async fn test_different_keys_run_concurrently() {
        let mut hub = LaneHub::<String>::new(8, Duration::from_secs(5));
        let runner = |_msg: String| async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let started = std::time::Instant::now();
        hub.dispatch("a", "x".into(), runner);
        hub.dispatch("b", "y".into(), runner);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            started.elapsed() < Duration::from_millis(450),
            "异 key 应并发（实际 {:?}）",
            started.elapsed()
        );
        assert_eq!(hub.lane_count(), 2);
    }

    /// 空闲回收：空闲超时后 lane 退出，再来消息自动重建
    #[tokio::test]
    async fn test_idle_lane_is_reclaimed() {
        let mut hub = LaneHub::<String>::new(8, Duration::from_millis(80));
        let counter = Arc::new(AtomicUsize::new(0));
        let runner = {
            let counter = Arc::clone(&counter);
            move |_msg: String| {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }
        };
        hub.dispatch("k", "m1".into(), runner.clone());
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        // 超过 idle_timeout 后，lane 任务应已退出（tx 关闭）
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(hub.lane_count(), 0, "空闲 lane 应被回收");

        // 再来消息：重建并执行
        hub.dispatch("k", "m2".into(), runner.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 2, "重建后仍能执行");
    }

    /// 有界队列：队列满时返回 QueueFull，不阻塞调用方
    #[tokio::test]
    async fn test_queue_full_is_reported() {
        let mut hub = LaneHub::<String>::new(1, Duration::from_secs(5));
        let (gate_tx, gate_rx) = test_mpsc::channel::<()>(1);
        let gate_rx = Arc::new(tokio::sync::Mutex::new(gate_rx));
        let runner = {
            let gate_rx = Arc::clone(&gate_rx);
            move |_msg: String| {
                let gate_rx = Arc::clone(&gate_rx);
                async move {
                    // 第一条消息卡住，第二条才能把队列塞满
                    let mut rx = gate_rx.lock().await;
                    let _ = rx.recv().await;
                }
            }
        };
        assert_eq!(
            hub.dispatch("k", "first".into(), runner.clone()),
            DispatchOutcome::Recreated
        );
        // 等第一条开始执行（占住 runner）
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            hub.dispatch("k", "second".into(), runner.clone()),
            DispatchOutcome::Sent
        );
        assert_eq!(
            hub.dispatch("k", "third".into(), runner.clone()),
            DispatchOutcome::QueueFull,
            "容量 1 的 lane 在 runner 忙时应报 QueueFull"
        );
        gate_tx.send(()).await.ok();
    }

    /// 取消：cancel 会打断当前 runner future，后续消息继续执行
    #[tokio::test]
    async fn test_cancel_interrupts_current_turn() {
        let mut hub = LaneHub::<String>::new(8, Duration::from_secs(5));
        let finished = Arc::new(AtomicUsize::new(0));
        let cancelled_flag = Arc::new(AtomicUsize::new(0));
        let runner = {
            let finished = Arc::clone(&finished);
            let cancelled_flag = Arc::clone(&cancelled_flag);
            move |msg: String| {
                let finished = Arc::clone(&finished);
                let cancelled_flag = Arc::clone(&cancelled_flag);
                async move {
                    if msg == "slow" {
                        // 模拟长回合：被 cancel 时 future 被 drop，不会走到 finished
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        cancelled_flag.fetch_add(1, Ordering::SeqCst);
                    }
                    finished.fetch_add(1, Ordering::SeqCst);
                }
            }
        };
        hub.dispatch("k", "slow".into(), runner.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(hub.cancel("k"), "lane 存在时应能取消");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(finished.load(Ordering::SeqCst), 0, "长回合应被打断");
        assert_eq!(cancelled_flag.load(Ordering::SeqCst), 0);
        // 队列后续消息仍可执行
        hub.dispatch("k", "fast".into(), runner.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(finished.load(Ordering::SeqCst), 1);
        assert!(!hub.cancel("missing"), "未知 key 返回 false");
    }
}
