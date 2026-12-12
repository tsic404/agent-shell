//! 语义定位引擎（设计文档 §14.3 `a11y::semantic_locator`）。
//!
//! 本期实现 `SemanticTarget::ByAccessibility { role, name, parent_role,
//! parent_name }` 策略：有父约束时先在各窗口内定位父元素、再在其子树内
//! 搜目标；无父约束则全窗口搜索。其它策略返回
//! [`AgentShellError::NotImplemented`]（结构上保留扩展位）。

use crate::atspi_bridge::{AtspiBridge, MAX_TRAVERSE_DEPTH};
use crate::tree::{ElementNode, WindowNode};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::SemanticTarget;
use async_trait::async_trait;
use std::future::Future;

/// 名称匹配谓词：`None` 表示不约束。
type NameFilter = Option<String>;

/// 全树遍历的结果条数上限：`--all` 在超大树上不会撑爆协议载荷，截断而非失败。
const MAX_SEARCH_RESULTS: usize = 10_000;

/// 语义定位的树读取依赖：生产走 [`AtspiBridge`]，测试注入假实现。
#[async_trait]
pub trait TreeSource: Send + Sync {
    /// 枚举全部窗口（语义定位的搜索空间）。
    async fn all_windows(&self) -> Result<Vec<WindowNode>>;
    /// 把窗口提升为可搜索的元素节点视图。
    async fn window_as_element(&self, window: &WindowNode) -> Result<ElementNode>;
    /// 枚举节点的直接子元素。
    async fn children(&self, node: &ElementNode) -> Result<Vec<ElementNode>>;
    /// 直接按 `(bus_name, path)` 读取元素（不做全树遍历）。
    ///
    /// `None` 表示依赖不支持直接读取（测试假实现），调用方回退到 DFS；
    /// `Some(Err(..))` 表示直接读取失败，由调用方决定是否回退。
    async fn element_at(&self, _bus: &str, _path: &str) -> Option<Result<ElementNode>> {
        None
    }
}

#[async_trait]
impl TreeSource for AtspiBridge {
    async fn all_windows(&self) -> Result<Vec<WindowNode>> {
        AtspiBridge::all_windows(self).await
    }

    async fn window_as_element(&self, window: &WindowNode) -> Result<ElementNode> {
        AtspiBridge::window_as_element(self, window).await
    }

    async fn children(&self, node: &ElementNode) -> Result<Vec<ElementNode>> {
        AtspiBridge::children(self, node).await
    }

    async fn element_at(&self, bus: &str, path: &str) -> Option<Result<ElementNode>> {
        // 直接读取失败时回退 DFS，保持「对象不存在 → WindowNotFound」等既有
        // 错误语义不变；成功路径（query 结果回传的二元组）则 O(1) 命中。
        match AtspiBridge::element_node_at(self, bus, path).await {
            Ok(node) => Some(Ok(node)),
            Err(_) => None,
        }
    }
}

/// 语义定位引擎。持有树读取依赖（生产为 [`AtspiBridge`]）；无独立状态。
pub struct SemanticLocator<B = AtspiBridge> {
    bridge: B,
}

impl<B: TreeSource> SemanticLocator<B> {
    pub fn new(bridge: B) -> Self {
        Self { bridge }
    }

    pub fn bridge(&self) -> &B {
        &self.bridge
    }

    /// 按语义描述定位元素（设计 §14.3 `locate()`）。
    pub async fn locate(&self, target: &SemanticTarget) -> Result<Vec<ElementNode>> {
        match target {
            SemanticTarget::ByAccessibility {
                role,
                name,
                parent_role,
                parent_name,
            } => {
                let mut results = Vec::new();
                'windows: for window in self.bridge.all_windows().await? {
                    let window_el = self.bridge.window_as_element(&window).await?;
                    match (parent_role, parent_name) {
                        (Some(prole), Some(pname)) => {
                            // 有父约束：先找父，再在父子树内搜目标
                            let parents = self
                                .find_elements(&window_el, Some(prole), Some(pname.clone()))
                                .await?;
                            for parent in parents {
                                let found = self
                                    .find_elements(&parent, role.as_deref(), name.clone())
                                    .await?;
                                results.extend(
                                    found
                                        .into_iter()
                                        .take(MAX_SEARCH_RESULTS.saturating_sub(results.len())),
                                );
                                if results.len() >= MAX_SEARCH_RESULTS {
                                    break 'windows;
                                }
                            }
                        }
                        _ => {
                            // 无父约束：全窗口搜索
                            let found = self
                                .find_elements(&window_el, role.as_deref(), name.clone())
                                .await?;
                            results.extend(
                                found
                                    .into_iter()
                                    .take(MAX_SEARCH_RESULTS.saturating_sub(results.len())),
                            );
                            if results.len() >= MAX_SEARCH_RESULTS {
                                break;
                            }
                        }
                    }
                }
                Ok(results)
            }
            other => Err(AgentShellError::NotImplemented(format!(
                "locator strategy: {other:?}"
            ))),
        }
    }

    /// 按 AT-SPI `(bus_name, path)` 二元组定位元素（`a11y.action` 的 path
    /// 定位，§14.4）。
    ///
    /// `a11y.query` 返回的每个元素携带 `bus_name` 与 `path`；AT-SPI 对象
    /// 路径只在 bus_name 内唯一，两应用可同 path——仅按 path 匹配会在歧义
    /// 时误命中首个元素（可能对错误应用执行破坏性动作）。故：
    /// - `bus` 为 `Some` 时精确匹配 `(bus_name, path)`（query 联动传入）；
    /// - `bus` 为 `None` 时按 path 匹配，但命中多个不同 bus_name 的元素时
    ///   返回歧义错误，绝不静默取第一个。
    ///
    /// 找不到返回 [`AgentShellError::WindowNotFound`]。
    pub async fn locate_by_path(&self, bus: Option<&str>, path: &str) -> Result<ElementNode> {
        // 调用方带着 `a11y.query` 返回的 bus 时直接读目标对象，避免为定位
        // 一个已知路径遍历整棵桌面树（大树上会耗尽 C-154 命令预算）。
        if let Some(bus) = bus {
            if let Some(found) = self.bridge.element_at(bus, path).await {
                return found;
            }
        }
        let mut matches: Vec<ElementNode> = Vec::new();
        for window in self.bridge.all_windows().await? {
            let root = self.bridge.window_as_element(&window).await?;
            self.collect_by_path(&root, bus, path, 0, &mut matches)
                .await?;
        }
        // 去重：同一节点可能经多窗口子树重复出现（嵌入/远程对象），按
        // `(bus_name, path)` 二元组去重后再判定。
        matches.sort_by(|a, b| {
            (a.bus_name.as_str(), a.path.as_str()).cmp(&(b.bus_name.as_str(), b.path.as_str()))
        });
        matches.dedup_by(|a, b| a.bus_name == b.bus_name && a.path == b.path);
        match matches.as_slice() {
            [] => Err(AgentShellError::WindowNotFound(format!("a11y path {path}"))),
            [one] => Ok(one.clone()),
            many => {
                let buses: Vec<&str> = many.iter().map(|n| n.bus_name.as_str()).collect();
                Err(AgentShellError::WindowNotFound(format!(
                    "a11y path {path} is ambiguous across bus names [{}]; pass --bus to disambiguate",
                    buses.join(", ")
                )))
            }
        }
    }

    /// 按 `(bus_name, path)` DFS 收集命中；`bus` 为 `None` 时退化为仅按
    /// path 过滤。子节点读取失败向上传播（瞬时 D-Bus 错误不被折叠为
    /// 「未找到」，避免掩盖后端故障）。
    async fn collect_by_path(
        &self,
        node: &ElementNode,
        bus: Option<&str>,
        path: &str,
        depth: u8,
        out: &mut Vec<ElementNode>,
    ) -> Result<()> {
        if depth > MAX_TRAVERSE_DEPTH {
            tracing::warn!(
                path = %node.path,
                depth,
                "a11y tree traversal depth limit reached; truncating path lookup"
            );
            return Ok(());
        }
        if node.path == path && bus.is_none_or(|b| node.bus_name == b) {
            out.push(node.clone());
        }
        let children = match self.bridge.children(node).await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(path = %node.path, error = %e, "children fetch failed in path lookup");
                return Err(e);
            }
        };
        for child in &children {
            Box::pin(self.collect_by_path(child, bus, path, depth + 1, out)).await?;
        }
        Ok(())
    }

    /// 在子树内按 (role, name) 过滤搜索（DFS + 深度/条数保护）。
    ///
    /// `role`/`name` 均可选；两者同时为 `None` 时遍历全树（通配查询，
    /// 由 [`MAX_SEARCH_RESULTS`] 与 [`MAX_TRAVERSE_DEPTH`] 约束）。
    ///
    /// 子枚举超时（对端不回话）整体失败，不返回部分结果；其它子枚举失败按
    /// 既有降级截断该子树。
    pub fn find_elements(
        &self,
        root: &ElementNode,
        role: Option<&str>,
        name: NameFilter,
    ) -> impl Future<Output = Result<Vec<ElementNode>>> + Send + '_ {
        let root = root.clone();
        let role = role.map(str::to_string);
        async move {
            let mut out = Vec::new();
            self.search(&root, role.clone(), name.clone(), &mut out, 0)
                .await?;
            Ok(out)
        }
    }

    /// 递归 DFS。命中即收集（多结果）；深度/条数超限截断。
    async fn search(
        &self,
        node: &ElementNode,
        role: Option<String>,
        name: Option<String>,
        out: &mut Vec<ElementNode>,
        depth: u8,
    ) -> Result<()> {
        if depth > MAX_TRAVERSE_DEPTH {
            tracing::warn!(
                path = %node.path,
                depth,
                "a11y tree traversal depth limit reached; truncating"
            );
            return Ok(());
        }
        if out.len() >= MAX_SEARCH_RESULTS {
            return Ok(());
        }
        // name 为精确匹配（审查定案）：语义目标给出的是控件可访问名
        // 全文；子串容忍会误命中前缀重叠的相邻控件（如 "保存" 命中
        // "保存并关闭"）。
        let matches = role.as_deref().is_none_or(|r| node.role.matches_name(r))
            && name.as_deref().is_none_or(|n| node.name == n);
        if matches {
            out.push(node.clone());
        }
        let children = match self.bridge.children(node).await {
            Ok(c) => c,
            // 超时是对端不回话：继续只会把整条命令拖过预算并掩盖后端故障。
            Err(e) if e.is_timeout() => return Err(e),
            Err(e) => {
                tracing::debug!(path = %node.path, error = %e, "children fetch failed");
                return Ok(());
            }
        };
        for child in &children {
            Box::pin(self.search(child, role.clone(), name.clone(), out, depth + 1)).await?;
            if out.len() >= MAX_SEARCH_RESULTS {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{AtspiRole, AtspiState, WindowNode};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn element_on_bus(bus: &str, path: &str, role_name: &str, name: &str) -> ElementNode {
        ElementNode {
            bus_name: bus.into(),
            path: path.into(),
            name: name.into(),
            role: AtspiRole {
                code: 43,
                name: role_name.into(),
            },
            states: AtspiState(0),
        }
    }

    fn element_at(path: &str, role_name: &str, name: &str) -> ElementNode {
        element_on_bus(":1.0", path, role_name, name)
    }

    /// 假树源：以 path 为键的静态子树，供遍历测试注入。
    struct FakeTree {
        children: std::collections::HashMap<String, Vec<ElementNode>>,
    }

    #[async_trait]
    impl TreeSource for FakeTree {
        async fn all_windows(&self) -> Result<Vec<WindowNode>> {
            Ok(vec![])
        }

        async fn window_as_element(&self, _window: &WindowNode) -> Result<ElementNode> {
            Err(AgentShellError::NotImplemented("fake tree".into()))
        }

        async fn children(&self, node: &ElementNode) -> Result<Vec<ElementNode>> {
            Ok(self.children.get(&node.path).cloned().unwrap_or_default())
        }
    }

    /// 多窗口假树源：验证跨窗口累加的全局条数上限。
    struct FakeWindows {
        windows: Vec<WindowNode>,
        roots: std::collections::HashMap<String, ElementNode>,
        children: std::collections::HashMap<String, Vec<ElementNode>>,
    }

    #[async_trait]
    impl TreeSource for FakeWindows {
        async fn all_windows(&self) -> Result<Vec<WindowNode>> {
            Ok(self.windows.clone())
        }

        async fn window_as_element(&self, window: &WindowNode) -> Result<ElementNode> {
            self.roots
                .get(&window.path)
                .cloned()
                .ok_or_else(|| AgentShellError::WindowNotFound(window.path.clone()))
        }

        async fn children(&self, node: &ElementNode) -> Result<Vec<ElementNode>> {
            Ok(self.children.get(&node.path).cloned().unwrap_or_default())
        }
    }

    fn fake_locator() -> SemanticLocator<FakeTree> {
        let mut children = std::collections::HashMap::new();
        children.insert(
            "/root".to_string(),
            vec![
                element_at("/root/btn1", "push button", "OK"),
                element_at("/root/btn2", "push button", "Cancel"),
                element_at("/root/panel", "panel", "pane"),
            ],
        );
        children.insert(
            "/root/panel".to_string(),
            vec![element_at("/root/panel/text", "text", "hello")],
        );
        SemanticLocator::new(FakeTree { children })
    }

    #[test]
    fn role_matching_normalizes_separators() {
        let role = element_at("/x", "push button", "").role;
        assert!(role.matches_name("push button"));
        assert!(role.matches_name("Push Button"));
        assert!(role.matches_name("push_button"));
        assert!(role.matches_name("pushbutton"));
        assert!(!role.matches_name("text"));
    }

    #[tokio::test]
    async fn find_elements_without_filter_enumerates_full_tree() {
        // --all 依赖 (None, None) 真正遍历全树，而非短路返回空。
        let locator = fake_locator();
        let root = element_at("/root", "frame", "win");
        let found = locator
            .find_elements(&root, None, None)
            .await
            .expect("full-tree enumeration must not time out");
        let paths: Vec<&str> = found.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/root",
                "/root/btn1",
                "/root/btn2",
                "/root/panel",
                "/root/panel/text"
            ],
            "full-tree enumeration must return root and all descendants"
        );
    }

    #[tokio::test]
    async fn find_elements_with_role_filter_keeps_filtering() {
        // all=true 不再覆盖 role/name：daemon 原样透传，role 过滤仍生效。
        let locator = fake_locator();
        let root = element_at("/root", "frame", "win");
        let found = locator
            .find_elements(&root, Some("push button"), None)
            .await
            .expect("filtered search must not time out");
        let paths: Vec<&str> = found.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/root/btn1", "/root/btn2"],
            "role filter must still apply: {found:?}"
        );
    }

    /// 子枚举恒失败的单窗口树源：区分「超时」与普通读失败的遍历边界。
    struct FailingChildren {
        is_timeout: bool,
    }

    #[async_trait]
    impl TreeSource for FailingChildren {
        async fn all_windows(&self) -> Result<Vec<WindowNode>> {
            Ok(vec![WindowNode {
                bus_name: ":1.0".into(),
                path: "/win".into(),
                name: "win".into(),
                states: AtspiState(0),
            }])
        }

        async fn window_as_element(&self, _window: &WindowNode) -> Result<ElementNode> {
            Ok(element_at("/win", "frame", "win"))
        }

        async fn children(&self, _node: &ElementNode) -> Result<Vec<ElementNode>> {
            if self.is_timeout {
                Err(AgentShellError::Timeout(
                    "atspi ChildCount on :1.0 /win did not answer within 1500ms".into(),
                ))
            } else {
                Err(AgentShellError::DBus(
                    "atspi ChildCount: object gone".into(),
                ))
            }
        }
    }

    fn unfiltered_target() -> SemanticTarget {
        SemanticTarget::ByAccessibility {
            role: None,
            name: None,
            parent_role: None,
            parent_name: None,
        }
    }

    #[tokio::test]
    async fn locate_fails_when_child_enumeration_times_out() {
        // 不回话节点必须让整条查询失败：把超时折成「没找到」会掩盖后端故障，
        // 也让 daemon 侧查询预算失去意义。
        let locator = SemanticLocator::new(FailingChildren { is_timeout: true });
        let err = locator
            .locate(&unfiltered_target())
            .await
            .expect_err("a timed-out node must fail the whole query");
        assert!(err.is_timeout(), "expected a timeout error, got {err:?}");
    }

    #[tokio::test]
    async fn locate_keeps_partial_results_when_child_read_fails_without_timeout() {
        // 既有降级不变：普通读失败（节点已销毁/实现不完整）只截断该子树。
        let locator = SemanticLocator::new(FailingChildren { is_timeout: false });
        let found = locator
            .locate(&unfiltered_target())
            .await
            .expect("non-timeout child failures remain degradations");
        let paths: Vec<&str> = found.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(paths, vec!["/win"], "only the unreadable subtree is lost");
    }

    /// 直接读取型假源：统计全树入口调用次数。
    struct DirectSource {
        direct: ElementNode,
        tree_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl TreeSource for DirectSource {
        async fn all_windows(&self) -> Result<Vec<WindowNode>> {
            self.tree_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        }

        async fn window_as_element(&self, _window: &WindowNode) -> Result<ElementNode> {
            Err(AgentShellError::NotImplemented("direct source".into()))
        }

        async fn children(&self, _node: &ElementNode) -> Result<Vec<ElementNode>> {
            Ok(vec![])
        }

        async fn element_at(&self, bus: &str, path: &str) -> Option<Result<ElementNode>> {
            (bus == self.direct.bus_name && path == self.direct.path)
                .then(|| Ok(self.direct.clone()))
        }
    }

    #[tokio::test]
    async fn locate_by_path_with_bus_uses_direct_lookup_without_tree_walk() {
        // AC-116 的 a11y 腿：query 结果自带 bus，动作定位不应为已知路径遍历整棵
        // 桌面树（大树上会耗尽命令预算）。
        let calls = Arc::new(AtomicUsize::new(0));
        let target = element_at("/win/btn", "push button", "OK");
        let locator = SemanticLocator::new(DirectSource {
            direct: target,
            tree_calls: Arc::clone(&calls),
        });

        let found = locator
            .locate_by_path(Some(":1.0"), "/win/btn")
            .await
            .expect("direct lookup must resolve the target");
        assert_eq!(found.path, "/win/btn");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "direct lookup must not enumerate the whole tree"
        );

        // 无 bus 时仍需遍历（跨 bus 同 path 的歧义只能靠 DFS 判定）。
        let err = locator
            .locate_by_path(None, "/win/btn")
            .await
            .expect_err("empty tree must not resolve without a bus");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn locate_caps_results_globally_across_windows() {
        // MAX_SEARCH_RESULTS 是整次查询硬上限，跨窗口累加不可 N×。
        let mut windows = Vec::new();
        let mut roots = std::collections::HashMap::new();
        let mut children = std::collections::HashMap::new();
        for w in 0..2 {
            let wpath = format!("/win{w}");
            windows.push(WindowNode {
                bus_name: ":1.0".into(),
                path: wpath.clone(),
                name: format!("win{w}"),
                states: AtspiState(0),
            });
            roots.insert(wpath.clone(), element_at(&wpath, "frame", "win"));
            let leaves: Vec<ElementNode> = (0..5999)
                .map(|i| element_at(&format!("{wpath}/c{i}"), "push button", "leaf"))
                .collect();
            children.insert(wpath, leaves);
        }
        let locator = SemanticLocator::new(FakeWindows {
            windows,
            roots,
            children,
        });
        let found = locator
            .locate(&SemanticTarget::ByAccessibility {
                role: None,
                name: None,
                parent_role: None,
                parent_name: None,
            })
            .await
            .expect("locate");
        assert_eq!(
            found.len(),
            MAX_SEARCH_RESULTS,
            "global cap must bound cross-window accumulation"
        );
    }

    #[tokio::test]
    async fn locate_by_path_finds_nested_element_across_windows() {
        // `a11y.action` 的 path 定位：路径在单 bus 内唯一，跨窗口 DFS 命中
        // 后返回完整 ElementNode（含 bus_name 以构造 Action 代理）。
        let windows = vec![WindowNode {
            bus_name: ":1.0".into(),
            path: "/win0".into(),
            name: "win0".into(),
            states: AtspiState(0),
        }];
        let mut roots = std::collections::HashMap::new();
        roots.insert("/win0".to_string(), element_at("/win0", "frame", "win0"));
        let mut children = std::collections::HashMap::new();
        children.insert(
            "/win0".to_string(),
            vec![element_at("/win0/btn", "push button", "OK")],
        );
        let locator = SemanticLocator::new(FakeWindows {
            windows,
            roots,
            children,
        });

        // 无 bus：单命中，path-only 仍可定位。
        let found = locator
            .locate_by_path(None, "/win0/btn")
            .await
            .expect("path must resolve");
        assert_eq!(found.path, "/win0/btn");
        assert_eq!(found.bus_name, ":1.0");
        assert_eq!(found.role.name, "push button");

        // 带 bus：精确命中同一元素。
        let found = locator
            .locate_by_path(Some(":1.0"), "/win0/btn")
            .await
            .expect("tuple match must resolve");
        assert_eq!(found.path, "/win0/btn");
    }

    #[tokio::test]
    async fn locate_by_path_tuple_match_disambiguates_same_path_across_buses() {
        // 两个应用各有一个 path 为 /btn 的元素但 bus 不同：仅按 path 是歧义，
        // 必须报错而非静默取第一个；带 bus 精确命中目标应用。
        let windows = vec![
            WindowNode {
                bus_name: ":1.1".into(),
                path: "/w1".into(),
                name: "w1".into(),
                states: AtspiState(0),
            },
            WindowNode {
                bus_name: ":1.2".into(),
                path: "/w2".into(),
                name: "w2".into(),
                states: AtspiState(0),
            },
        ];
        let mut roots = std::collections::HashMap::new();
        roots.insert(
            "/w1".to_string(),
            element_on_bus(":1.1", "/w1", "frame", "w1"),
        );
        roots.insert(
            "/w2".to_string(),
            element_on_bus(":1.2", "/w2", "frame", "w2"),
        );
        let mut children = std::collections::HashMap::new();
        children.insert(
            "/w1".to_string(),
            vec![element_on_bus(":1.1", "/btn", "push button", "OK")],
        );
        children.insert(
            "/w2".to_string(),
            vec![element_on_bus(":1.2", "/btn", "push button", "OK")],
        );
        let locator = SemanticLocator::new(FakeWindows {
            windows,
            roots,
            children,
        });

        // 无 bus：歧义错误，绝不取第一个。
        let err = locator
            .locate_by_path(None, "/btn")
            .await
            .expect_err("ambiguous path must fail");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)), "{err:?}");

        // 带 bus：精确命中目标应用。
        let found = locator
            .locate_by_path(Some(":1.2"), "/btn")
            .await
            .expect("tuple match must resolve");
        assert_eq!(found.bus_name, ":1.2");
        assert_eq!(found.path, "/btn");
    }

    #[tokio::test]
    async fn locate_by_path_returns_window_not_found_for_unknown_path() {
        let windows = vec![WindowNode {
            bus_name: ":1.0".into(),
            path: "/win0".into(),
            name: "win0".into(),
            states: AtspiState(0),
        }];
        let mut roots = std::collections::HashMap::new();
        roots.insert("/win0".to_string(), element_at("/win0", "frame", "win0"));
        let locator = SemanticLocator::new(FakeWindows {
            windows,
            roots,
            children: std::collections::HashMap::new(),
        });

        let err = locator
            .locate_by_path(None, "/does/not/exist")
            .await
            .expect_err("unknown path must fail");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)), "{err:?}");
    }

    fn window_at(path: &str) -> WindowNode {
        WindowNode {
            bus_name: ":1.0".into(),
            path: path.into(),
            name: path.into(),
            states: AtspiState(0),
        }
    }

    /// 单窗口树：对话框 Settings 与 Other 各含一个同名按钮，用于父约束测试。
    fn dialog_tree() -> FakeWindows {
        let mut roots = std::collections::HashMap::new();
        roots.insert("/win".to_string(), element_at("/win", "frame", "win"));
        let mut children = std::collections::HashMap::new();
        children.insert(
            "/win".to_string(),
            vec![
                element_at("/win/dlg", "dialog", "Settings"),
                element_at("/win/other", "dialog", "Other"),
            ],
        );
        children.insert(
            "/win/dlg".to_string(),
            vec![element_at("/win/dlg/btn", "push button", "OK")],
        );
        children.insert(
            "/win/other".to_string(),
            vec![element_at("/win/other/btn", "push button", "OK")],
        );
        FakeWindows {
            windows: vec![window_at("/win")],
            roots,
            children,
        }
    }

    #[tokio::test]
    async fn locate_with_parent_constraint_searches_only_parent_subtree() {
        let locator = SemanticLocator::new(dialog_tree());
        let target = SemanticTarget::ByAccessibility {
            role: Some("push button".into()),
            name: Some("OK".into()),
            parent_role: Some("dialog".into()),
            parent_name: Some("Settings".into()),
        };
        let found = locator.locate(&target).await.expect("parent-scoped locate");
        let paths: Vec<&str> = found.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/win/dlg/btn"],
            "target under the other dialog must not match"
        );

        // 父约束下不指定目标：返回父元素及其子树。
        let target = SemanticTarget::ByAccessibility {
            role: None,
            name: None,
            parent_role: Some("dialog".into()),
            parent_name: Some("Settings".into()),
        };
        let found = locator.locate(&target).await.expect("parent subtree");
        let paths: Vec<&str> = found.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(paths, vec!["/win/dlg", "/win/dlg/btn"]);
    }

    #[tokio::test]
    async fn locate_with_only_one_parent_constraint_ignores_parent() {
        // 只有 parent_role、没有 parent_name 不构成父约束：按全窗口搜索。
        let locator = SemanticLocator::new(dialog_tree());
        let target = SemanticTarget::ByAccessibility {
            role: Some("push button".into()),
            name: None,
            parent_role: Some("dialog".into()),
            parent_name: None,
        };
        let found = locator.locate(&target).await.expect("unscoped locate");
        let paths: Vec<&str> = found.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(paths, vec!["/win/dlg/btn", "/win/other/btn"]);
    }

    #[tokio::test]
    async fn find_elements_matches_name_exactly() {
        let mut children = std::collections::HashMap::new();
        children.insert(
            "/root".to_string(),
            vec![
                element_at("/root/save", "push button", "Save"),
                element_at("/root/save_close", "push button", "Save and close"),
            ],
        );
        let locator = SemanticLocator::new(FakeTree { children });
        let root = element_at("/root", "frame", "win");

        let found = locator
            .find_elements(&root, None, Some("Save".into()))
            .await
            .expect("exact-name search");
        let paths: Vec<&str> = found.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/root/save"],
            "prefix-overlapping names must not match"
        );

        let found = locator
            .find_elements(&root, Some("push button"), Some("Save and close".into()))
            .await
            .expect("role+name search");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "/root/save_close");
    }

    #[tokio::test]
    async fn locate_returns_not_implemented_for_other_strategies() {
        let locator = fake_locator();
        let err = locator
            .locate(&SemanticTarget::Active)
            .await
            .expect_err("non-accessibility strategy is not implemented here");
        assert!(matches!(err, AgentShellError::NotImplemented(_)), "{err:?}");
        assert!(err.to_string().contains("locator strategy"), "{err}");
    }

    struct WindowEnumerationFails;

    #[async_trait]
    impl TreeSource for WindowEnumerationFails {
        async fn all_windows(&self) -> Result<Vec<WindowNode>> {
            Err(AgentShellError::Timeout("all_windows timed out".into()))
        }

        async fn window_as_element(&self, _window: &WindowNode) -> Result<ElementNode> {
            unreachable!("window_as_element is not reached when enumeration fails")
        }

        async fn children(&self, _node: &ElementNode) -> Result<Vec<ElementNode>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn locate_propagates_window_enumeration_failure() {
        let locator = SemanticLocator::new(WindowEnumerationFails);
        let err = locator
            .locate(&unfiltered_target())
            .await
            .expect_err("window enumeration failure must propagate");
        assert!(err.is_timeout(), "{err:?}");
    }

    struct WindowElementFails {
        windows: Vec<WindowNode>,
    }

    #[async_trait]
    impl TreeSource for WindowElementFails {
        async fn all_windows(&self) -> Result<Vec<WindowNode>> {
            Ok(self.windows.clone())
        }

        async fn window_as_element(&self, window: &WindowNode) -> Result<ElementNode> {
            Err(AgentShellError::WindowNotFound(window.path.clone()))
        }

        async fn children(&self, _node: &ElementNode) -> Result<Vec<ElementNode>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn locate_propagates_window_element_failure() {
        let locator = SemanticLocator::new(WindowElementFails {
            windows: vec![window_at("/win")],
        });
        let err = locator
            .locate(&unfiltered_target())
            .await
            .expect_err("window element failure must propagate");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)), "{err:?}");
    }

    /// 直接读取返回错误时不得被吞掉：错误原样上抛（只有 `None` 才回退 DFS）。
    struct DirectReadFails(FakeWindows);

    #[async_trait]
    impl TreeSource for DirectReadFails {
        async fn all_windows(&self) -> Result<Vec<WindowNode>> {
            self.0.all_windows().await
        }

        async fn window_as_element(&self, window: &WindowNode) -> Result<ElementNode> {
            self.0.window_as_element(window).await
        }

        async fn children(&self, node: &ElementNode) -> Result<Vec<ElementNode>> {
            self.0.children(node).await
        }

        async fn element_at(&self, _bus: &str, _path: &str) -> Option<Result<ElementNode>> {
            Some(Err(AgentShellError::DBus("object gone".into())))
        }
    }

    #[tokio::test]
    async fn locate_by_path_propagates_direct_read_error() {
        let mut roots = std::collections::HashMap::new();
        roots.insert("/win".to_string(), element_at("/win", "frame", "win"));
        let mut children = std::collections::HashMap::new();
        children.insert(
            "/win".to_string(),
            vec![element_at("/win/btn", "push button", "OK")],
        );
        let locator = SemanticLocator::new(DirectReadFails(FakeWindows {
            windows: vec![window_at("/win")],
            roots,
            children,
        }));

        let err = locator
            .locate_by_path(Some(":1.0"), "/win/btn")
            .await
            .expect_err("direct read failure must not be silently retried");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(err.to_string().contains("object gone"), "{err}");
    }

    /// 深度保护：超过 MAX_TRAVERSE_DEPTH 的节点不被访问（截断而非失败）。
    #[tokio::test]
    async fn locate_by_path_truncates_at_depth_limit() {
        let mut roots = std::collections::HashMap::new();
        roots.insert("/win".to_string(), element_at("/win", "frame", "win"));
        let mut children = std::collections::HashMap::new();
        children.insert(
            "/win".to_string(),
            vec![element_at("/win/n1", "panel", "n1")],
        );
        for i in 1..30 {
            children.insert(
                format!("/win/n{i}"),
                vec![element_at(&format!("/win/n{}", i + 1), "panel", "n")],
            );
        }
        let locator = SemanticLocator::new(FakeWindows {
            windows: vec![window_at("/win")],
            roots,
            children,
        });

        let found = locator
            .locate_by_path(None, "/win/n10")
            .await
            .expect("node within depth limit");
        assert_eq!(found.path, "/win/n10");

        let err = locator
            .locate_by_path(None, "/win/n25")
            .await
            .expect_err("node beyond depth limit must not be visited");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)), "{err:?}");
    }

    #[tokio::test]
    async fn locate_by_path_propagates_child_enumeration_timeout() {
        let locator = SemanticLocator::new(FailingChildren { is_timeout: true });
        let err = locator
            .locate_by_path(None, "/win")
            .await
            .expect_err("timeout while walking to the target must propagate");
        assert!(err.is_timeout(), "{err:?}");
    }

    #[tokio::test]
    async fn locate_by_path_deduplicates_same_element_across_windows() {
        let shared = element_at("/shared", "push button", "OK");
        let mut roots = std::collections::HashMap::new();
        roots.insert("/w1".to_string(), element_at("/w1", "frame", "w1"));
        roots.insert("/w2".to_string(), element_at("/w2", "frame", "w2"));
        let mut children = std::collections::HashMap::new();
        children.insert("/w1".to_string(), vec![shared.clone()]);
        children.insert("/w2".to_string(), vec![shared]);
        let locator = SemanticLocator::new(FakeWindows {
            windows: vec![window_at("/w1"), window_at("/w2")],
            roots,
            children,
        });

        let found = locator
            .locate_by_path(None, "/shared")
            .await
            .expect("same (bus,path) from two windows is one match");
        assert_eq!(found.path, "/shared");
        assert_eq!(found.bus_name, ":1.0");
    }
}
