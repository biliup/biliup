//! 按负载自动选节点（§10.2「动态负载均衡」倾向 A：控制面仲裁、不漂移）。
//!
//! 动态领取、首次放置和管理员移除节点复用相同的账号、标签和钩子约束。
//! 已经在录的房间不会因为负载变化被挪走（D9）。
//!
//! 先按硬约束筛：不在移除中、在线、版本够新、登记了模板要用的账号、带钩子的房间只给允许钩子的节点、
//! 带齐房间要求的标签；
//! 再按软指标排：下载池空位（容量 − 占用）多的优先，其次分到的房间少的，再次录制目录剩余空间大的，
//! 都一样时取 id 小的，结果可复现。

use super::labels;
use super::protocol::DESIRED_STATE_SINCE;

/// 参与挑选的一台节点此刻的情况
#[derive(Debug, Clone, Default)]
pub struct Candidate {
    pub id: i64,
    pub name: String,
    pub online: bool,
    pub dynamic: bool,
    /// 正在「移除并自动改派」
    pub removing: bool,
    /// Fleet 协议次版本低于 [`DESIRED_STATE_SINCE`]、收不了房间时是它的次版本
    pub outdated: Option<u32>,
    pub allow_hooks: bool,
    pub accounts: Vec<u64>,
    pub labels: Vec<String>,
    /// 最近一次心跳里的下载池
    pub download_capacity: usize,
    pub download_occupied: usize,
    /// 控制面分派给它的房间数
    pub assigned_rooms: i64,
    /// 录制目录剩余空间（字节）；没有上报时按 0 算
    pub disk_available: Option<u64>,
}

/// 房间对节点的要求
#[derive(Debug, Clone, Copy, Default)]
pub struct Needs<'a> {
    pub hooks: bool,
    pub account: Option<u64>,
    /// 房间要求的标签，节点必须全有
    pub labels: &'a [String],
}

/// 一台节点为什么不能选
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    Offline,
    Removing,
    /// 节点的 Fleet 协议次版本
    Outdated(u32),
    NoHooks,
    MissingAccount(u64),
    /// 节点缺的标签
    MissingLabels(Vec<String>),
}

impl Rejected {
    pub fn describe(&self) -> String {
        match self {
            Rejected::Offline => "离线".into(),
            Rejected::Removing => "正在移除".into(),
            Rejected::Outdated(proto) => outdated_reason(*proto),
            Rejected::NoHooks => "不允许钩子".into(),
            Rejected::MissingAccount(mid) => format!("没有登记 B 站账号 {mid}"),
            Rejected::MissingLabels(missing) => format!("缺少标签{}", labels::quoted(missing)),
        }
    }
}

/// 节点收不了房间时说的是 Fleet 协议次版本，不是 biliup 的版本号：两者不同步，升级到哪个版本才够由协议决定
pub fn outdated_reason(proto: u32) -> String {
    format!("Fleet 协议版本是 {proto}，需要至少 {DESIRED_STATE_SINCE}")
}

pub(super) fn check(candidate: &Candidate, needs: Needs) -> Result<(), Rejected> {
    if candidate.removing {
        return Err(Rejected::Removing);
    }
    if !candidate.online {
        return Err(Rejected::Offline);
    }
    if let Some(proto) = candidate.outdated {
        return Err(Rejected::Outdated(proto));
    }
    if needs.hooks && !candidate.allow_hooks {
        return Err(Rejected::NoHooks);
    }
    if let Some(mid) = needs.account
        && !candidate.accounts.contains(&mid)
    {
        return Err(Rejected::MissingAccount(mid));
    }
    let missing = labels::missing(&candidate.labels, needs.labels);
    if !missing.is_empty() {
        return Err(Rejected::MissingLabels(missing));
    }
    Ok(())
}

pub(super) fn free_slots(candidate: &Candidate) -> usize {
    candidate
        .download_capacity
        .saturating_sub(candidate.download_occupied)
}

/// 选一台节点；一台都不行时返回每台被排除的原因
pub fn choose(candidates: &[Candidate], needs: Needs) -> Result<i64, Vec<(String, Rejected)>> {
    let mut rejected = Vec::new();
    let mut eligible = Vec::new();
    for candidate in candidates {
        match check(candidate, needs) {
            Ok(()) => eligible.push(candidate),
            Err(reason) => rejected.push((candidate.name.clone(), reason)),
        }
    }
    eligible
        .into_iter()
        .min_by(|a, b| {
            free_slots(b)
                .cmp(&free_slots(a))
                .then(a.assigned_rooms.cmp(&b.assigned_rooms))
                .then(
                    b.disk_available
                        .unwrap_or(0)
                        .cmp(&a.disk_available.unwrap_or(0)),
                )
                .then(a.id.cmp(&b.id))
        })
        .map(|candidate| candidate.id)
        .ok_or(rejected)
}

/// 一台都选不出来时给界面看的说明
pub fn explain(rejected: &[(String, Rejected)]) -> String {
    if rejected.is_empty() {
        return "没有节点可选：还没有节点加入".into();
    }
    let reasons: Vec<String> = rejected
        .iter()
        .map(|(name, reason)| format!("「{name}」{}", reason.describe()))
        .collect();
    format!("没有节点满足条件：{}", reasons.join("；"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, free: usize, assigned: i64, disk: u64) -> Candidate {
        Candidate {
            id,
            name: format!("n{id}"),
            online: true,
            allow_hooks: false,
            accounts: vec![1],
            download_capacity: 5,
            download_occupied: 5 - free,
            assigned_rooms: assigned,
            disk_available: Some(disk),
            ..Candidate::default()
        }
    }

    #[test]
    fn more_free_download_slots_win() {
        let nodes = [node(1, 1, 0, 900), node(2, 3, 4, 100), node(3, 2, 0, 900)];
        assert_eq!(choose(&nodes, Needs::default()), Ok(2));
    }

    #[test]
    fn a_full_node_is_still_a_last_resort() {
        let nodes = [node(1, 0, 0, 900)];
        assert_eq!(choose(&nodes, Needs::default()), Ok(1));
        let nodes = [node(1, 0, 0, 900), node(2, 1, 9, 1)];
        assert_eq!(choose(&nodes, Needs::default()), Ok(2));
    }

    #[test]
    fn ties_fall_back_to_fewer_rooms_then_more_disk_then_lower_id() {
        let nodes = [node(1, 2, 3, 900), node(2, 2, 1, 100)];
        assert_eq!(choose(&nodes, Needs::default()), Ok(2));
        let nodes = [node(1, 2, 1, 100), node(2, 2, 1, 900)];
        assert_eq!(choose(&nodes, Needs::default()), Ok(2));
        let nodes = [node(2, 2, 1, 500), node(1, 2, 1, 500)];
        assert_eq!(choose(&nodes, Needs::default()), Ok(1));
    }

    #[test]
    fn offline_and_outdated_nodes_are_skipped() {
        let mut offline = node(1, 5, 0, 900);
        offline.online = false;
        let mut outdated = node(2, 5, 0, 900);
        outdated.outdated = Some(0);
        let nodes = [offline.clone(), outdated.clone(), node(3, 1, 3, 1)];
        assert_eq!(choose(&nodes, Needs::default()), Ok(3));
        let rejected = choose(&[offline, outdated], Needs::default()).unwrap_err();
        assert_eq!(
            rejected,
            [
                ("n1".to_string(), Rejected::Offline),
                ("n2".to_string(), Rejected::Outdated(0))
            ]
        );
        assert_eq!(
            explain(&rejected),
            "没有节点满足条件：「n1」离线；「n2」Fleet 协议版本是 0，需要至少 1"
        );
    }

    #[test]
    fn a_node_being_removed_is_not_chosen() {
        let mut removing = node(1, 5, 0, 900);
        removing.removing = true;
        assert_eq!(
            choose(&[removing.clone(), node(2, 1, 3, 1)], Needs::default()),
            Ok(2)
        );
        let rejected = choose(&[removing], Needs::default()).unwrap_err();
        assert_eq!(rejected, [("n1".to_string(), Rejected::Removing)]);
        assert!(explain(&rejected).contains("「n1」正在移除"));
    }

    #[test]
    fn the_template_account_must_be_on_the_node() {
        let mut other = node(1, 5, 0, 900);
        other.accounts = vec![2];
        let needs = Needs {
            account: Some(1),
            ..Needs::default()
        };
        assert_eq!(choose(&[other.clone(), node(2, 1, 5, 1)], needs), Ok(2));
        assert_eq!(
            choose(&[other], needs).unwrap_err(),
            [("n1".to_string(), Rejected::MissingAccount(1))]
        );
    }

    #[test]
    fn hooked_rooms_only_go_to_nodes_that_allow_hooks() {
        let mut hooks = node(2, 1, 5, 1);
        hooks.allow_hooks = true;
        let needs = Needs {
            hooks: true,
            ..Needs::default()
        };
        assert_eq!(choose(&[node(1, 5, 0, 900), hooks], needs), Ok(2));
        assert_eq!(
            choose(&[node(1, 5, 0, 900)], needs).unwrap_err(),
            [("n1".to_string(), Rejected::NoHooks)]
        );
    }

    #[test]
    fn nodes_must_carry_every_required_label() {
        let required = vec!["海外".to_string(), "家庭宽带".to_string()];
        let needs = Needs {
            labels: &required,
            ..Needs::default()
        };
        let mut abroad = node(1, 5, 0, 900);
        abroad.labels = vec!["海外".into()];
        let mut both = node(2, 1, 5, 1);
        both.labels = vec!["家庭宽带".into(), "海外".into(), "GPU".into()];
        // 负载更轻的 1 缺标签，只能选 2
        assert_eq!(choose(&[abroad.clone(), both.clone()], needs), Ok(2));
        let rejected = choose(&[abroad.clone(), node(3, 5, 0, 900)], needs).unwrap_err();
        assert_eq!(
            rejected,
            [
                (
                    "n1".to_string(),
                    Rejected::MissingLabels(vec!["家庭宽带".into()])
                ),
                ("n3".to_string(), Rejected::MissingLabels(required.clone())),
            ]
        );
        assert_eq!(
            explain(&rejected),
            "没有节点满足条件：「n1」缺少标签「家庭宽带」；「n3」缺少标签「海外」「家庭宽带」"
        );
        // 不要求标签时标签不影响排序
        assert_eq!(choose(&[both, abroad], Needs::default()), Ok(1));
    }

    #[test]
    fn labels_are_checked_alongside_accounts_and_hooks() {
        let required = vec!["海外".to_string()];
        let needs = Needs {
            hooks: true,
            account: Some(1),
            labels: &required,
        };
        let mut labelled = node(1, 5, 0, 900);
        labelled.labels = required.clone();
        // 有标签但不允许钩子
        assert_eq!(
            choose(std::slice::from_ref(&labelled), needs).unwrap_err(),
            [("n1".to_string(), Rejected::NoHooks)]
        );
        labelled.allow_hooks = true;
        labelled.accounts = vec![2];
        assert_eq!(
            choose(std::slice::from_ref(&labelled), needs).unwrap_err(),
            [("n1".to_string(), Rejected::MissingAccount(1))]
        );
        labelled.accounts = vec![1];
        assert_eq!(choose(std::slice::from_ref(&labelled), needs), Ok(1));
        let mut outdated = labelled.clone();
        outdated.outdated = Some(0);
        assert_eq!(
            choose(&[outdated], needs).unwrap_err(),
            [("n1".to_string(), Rejected::Outdated(0))]
        );
    }

    #[test]
    fn no_nodes_at_all() {
        let rejected = choose(&[], Needs::default()).unwrap_err();
        assert!(rejected.is_empty());
        assert!(explain(&rejected).contains("还没有节点"));
    }
}
