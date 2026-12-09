//! Copy and units shared by every screen.
//!
//! Pure functions with no engine dependency, so a translated screen shows the same text as any
//! other and `cargo test` exercises them without a surface.

use crate::ui::theme::Tint;
use api::{RouteDecision, RouteTargetKind};
use proxy_core::{
    CustomRuleAction, CustomRuleMatch, EasyTierSettings, ParseReport, ProxyGroup, ProxyGroupKind,
    ProxyNode, ProxyProtocol, Subscription, TunnelMode,
};
use std::collections::HashMap;

/// The core's fixed mixed port; the label only ever changes with LAN sharing.
pub const PROXY_PORT: u16 = 7890;

/// This build's version, as the about card and the diagnostic text name it.
///
/// Read from the crate rather than written down: the release workflow stamps this crate's
/// `version` from the git tag, through the workspace's `[workspace.package]`
/// (`scripts/set-package-version.sh`), so a build can only report the version it really is.
/// A hardcoded literal here would outlive its own release.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Two-letter protocol marks for the node row's badge.
pub fn protocol_abbreviation(protocol: ProxyProtocol) -> &'static str {
    match protocol {
        ProxyProtocol::AnyTls => "AT",
        ProxyProtocol::Hysteria2 => "HY",
        ProxyProtocol::Vmess => "VM",
        ProxyProtocol::Vless => "VL",
        ProxyProtocol::Trojan => "TR",
        ProxyProtocol::Shadowsocks => "SS",
        ProxyProtocol::Http => "HT",
        ProxyProtocol::Socks5 => "SO",
    }
}

/// The status family a protocol belongs to, so groups read at a glance.
pub fn protocol_tint(protocol: ProxyProtocol) -> Tint {
    match protocol {
        ProxyProtocol::AnyTls | ProxyProtocol::Hysteria2 => Tint::Success,
        ProxyProtocol::Vmess | ProxyProtocol::Vless => Tint::Info,
        ProxyProtocol::Trojan => Tint::Dns,
        ProxyProtocol::Shadowsocks => Tint::Warning,
        ProxyProtocol::Http | ProxyProtocol::Socks5 => Tint::Danger,
    }
}

pub fn mode_label(mode: TunnelMode) -> &'static str {
    match mode {
        TunnelMode::Rule => "规则模式",
        TunnelMode::Global => "全局模式",
        TunnelMode::Direct => "直连模式",
    }
}

/// Only a phone offers EasyTier. Taking over every app's traffic needs a virtual
/// interface, and only Android's `VpnService` grants one without a privileged
/// helper; a desktop in system-proxy mode carries just the apps that honour the
/// proxy, so an overlay switch there promises a reach it cannot deliver — the
/// user asked for it held back. The browser channel could not start a native
/// core either. The settings stay device-local (they never enter
/// `SyncSnapshot`); a profile that already holds them keeps them, and only the
/// card and the request are gated.
pub const EASY_TIER_SUPPORTED: bool = cfg!(any(target_os = "android", target_os = "ios"));

/// The EasyTier settings a connection request may carry on this platform.
///
/// Disabled rather than erased: the profile keeps what was typed, but a
/// desktop or browser must not start the overlay even from a
/// profile that holds `enabled: true` — same rule as the card, one level
/// down, so a copied profile cannot smuggle the outbound onto a machine
/// that cannot route for it.
pub fn easy_tier_for_request(mut settings: EasyTierSettings) -> EasyTierSettings {
    if !EASY_TIER_SUPPORTED {
        settings.enabled = false;
    }
    settings
}

/// One entry per line, with blank lines and surrounding spaces removed.
pub fn easy_tier_lines(value: &str) -> Vec<String> {
    value
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// What stops an enabled EasyTier network from starting. Disabled settings may
/// stay incomplete, because filling them in is what the form is for.
pub fn easy_tier_problem(settings: &EasyTierSettings) -> Option<&'static str> {
    if !settings.enabled {
        return None;
    }
    if settings.network_name.trim().is_empty() {
        return Some("请填写 EasyTier 网络名称");
    }
    if !settings.peers.iter().any(|peer| !peer.trim().is_empty()) {
        return Some("至少填写一个 EasyTier 对端");
    }
    let ipv4 = settings.ipv4.trim();
    if !ipv4.is_empty() && ipv4.parse::<ipnet::Ipv4Net>().is_err() {
        return Some("EasyTier IPv4 必须是带前缀的地址，如 10.144.0.10/24");
    }
    if settings
        .routes
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|route| !route.is_empty())
        .any(|route| route.parse::<ipnet::Ipv4Net>().is_err())
    {
        return Some("EasyTier 路由必须是 CIDR，如 10.144.0.0/24");
    }
    None
}

/// The folded row's answer to "what is in there?"
pub fn easy_tier_summary(settings: &EasyTierSettings, lang: crate::i18n::Lang) -> String {
    let peers = settings
        .peers
        .iter()
        .filter(|peer| !peer.trim().is_empty())
        .count();
    crate::i18n::fill_at(
        lang,
        "对端 {} · 网段 {}",
        &[&peers, &settings.route_cidrs().len()],
    )
}

pub fn core_state_label(state: &str) -> &'static str {
    match state {
        "running" => "内核运行中",
        "stopped" => "内核已就绪",
        "checking" => "正在检测",
        _ => "内核不可用",
    }
}

/// The status family behind the core label: connected and idle share amber, and
/// only a missing core escalates to the danger color.
pub fn core_tint(connected: bool, state: &str) -> Tint {
    match (connected, state) {
        (true, _) => Tint::Success,
        (false, "unavailable") => Tint::Danger,
        _ => Tint::Warning,
    }
}

pub fn format_uptime(seconds: u64) -> String {
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

/// How long the core has been connected, in whole seconds.
///
/// Off the distance between two instants rather than accumulated one per traffic sample, which is
/// what let 运行时长 freeze beside a card saying 运行中: the figure used to be incremented once per
/// *successful read*, so it measured how many samples arrived, not how long the user had been
/// connected. Uptime is a claim about time; the poll only decides how often that claim is
/// refreshed, and `TrafficPollTick::Silent` is why a tick can pass without one.
///
/// Saturating, because a clock that steps backwards should report the figure short rather than
/// underflow it.
pub fn uptime_since(started: std::time::Instant, now: std::time::Instant) -> u64 {
    now.saturating_duration_since(started).as_secs()
}

/// What one tick of the traffic poll decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrafficPollTick {
    /// The core answered. Record the sample and go on.
    Sampled(api::CoreTraffic),
    /// The core did not answer. Go on regardless.
    ///
    /// This variant is the fix. The poll used to treat a failed read as the end of itself, which
    /// on a phone was its own first tick: `VpnService` reports the tunnel up before the core
    /// behind it answers, and on Android a read refused while the tunnel is still coming up comes
    /// back as the bridge's error *text*, which then fails to parse as JSON. One transient no at
    /// the moment of 启动代理 ended the poll for the rest of the session, and 总览 went on saying
    /// 运行中 above a `00:00` 运行时长 and a traffic chart that never moved again — with nothing on
    /// screen to say the reading had stopped. A core that has not answered *yet* is not a core
    /// that has gone away.
    Silent,
    /// This connection is no longer the poll's to watch.
    Stop,
}

/// One second of the traffic poll, decided without a core, a window or a clock.
///
/// `sample` is the read's outcome, and only a poll that has been superseded or a core the app no
/// longer believes is connected ends it. The two answers are deliberately different shapes: a
/// restart must stop, so that two loops cannot write one set of signals, while a refused read must
/// not, so that a slow tunnel costs one missing bar rather than the page's whole view of the
/// connection.
///
/// `poll_logs` ends on a failure and is right to — that page parks its own indicator and says it
/// is paused, so silence there is explained instead of sold as a live feed.
pub fn traffic_poll_tick(
    sample: Option<api::CoreTraffic>,
    connected: bool,
    current_generation: bool,
) -> TrafficPollTick {
    if !connected || !current_generation {
        return TrafficPollTick::Stop;
    }
    match sample {
        Some(traffic) => TrafficPollTick::Sampled(traffic),
        None => TrafficPollTick::Silent,
    }
}

pub fn format_data_amount(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;

    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    }
}

pub fn format_data_rate(bytes_per_second: u64) -> String {
    format!("{}/s", format_data_amount(bytes_per_second))
}

pub fn proxy_port_label(allow_lan: bool, lang: crate::i18n::Lang) -> String {
    if allow_lan {
        crate::i18n::fill_at(lang, "局域网代理 {}", &[&PROXY_PORT])
    } else {
        crate::i18n::fill_at(lang, "本地代理 {}", &[&PROXY_PORT])
    }
}

/// Latency text plus the status family it deserves: a miss reads as a failure.
pub fn format_latency(latency_ms: Option<u64>, error: Option<&str>) -> (String, Tint) {
    match (latency_ms, error) {
        (Some(0), _) => ("超时".to_owned(), Tint::Danger),
        (Some(ms), _) => {
            let tint = if ms < 150 {
                Tint::Success
            } else if ms < 400 {
                Tint::Warning
            } else {
                Tint::Danger
            };
            (format!("{ms} ms"), tint)
        }
        (None, Some(_)) => ("失败".to_owned(), Tint::Danger),
        (None, None) => ("—".to_owned(), Tint::Info),
    }
}

/// Every assertion in this file is about the Chinese wording, so the tests name the language they
/// ask for rather than inheriting one from a global a parallel test could have changed.
#[cfg(test)]
const ZH: crate::i18n::Lang = crate::i18n::Lang::Chinese;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_switches_to_hours_past_one() {
        assert_eq!(format_uptime(0), "00:00");
        assert_eq!(format_uptime(65), "01:05");
        assert_eq!(format_uptime(3_661), "1:01:01");
    }

    /// 运行时长 is a claim about time, not about how many traffic reads landed. Against the old
    /// one-per-sample count, the second assertion is the one that fails: five seconds without a
    /// single answer is five seconds the user was still connected.
    #[test]
    fn uptime_counts_the_clock_not_the_reads() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        assert_eq!(uptime_since(started, started), 0);
        assert_eq!(uptime_since(started, started + Duration::from_secs(59)), 59);
        assert_eq!(uptime_since(started, started + Duration::from_secs(60)), 60);
        // Whole seconds, not rounded: the figure is read again a second later, and a second
        // spent is a second the user was connected.
        assert_eq!(
            uptime_since(started, started + Duration::from_millis(1_999)),
            1
        );
        // A clock that goes backwards cannot underflow the figure into a crash or a wrap.
        assert_eq!(uptime_since(started + Duration::from_secs(9), started), 0);
    }

    /// A core that has not answered is not a core that has gone away.
    ///
    /// This is the defect the phone showed: 运行时长 frozen at `00:00` and the traffic chart flat,
    /// beside a card claiming 运行中. The poll ended itself on the first failed read, and on
    /// Android the read after 启动代理 fails because the tunnel is still coming up. Put the old
    /// rule back — end the poll when the read fails — and the second assertion here is the one
    /// that says so.
    #[test]
    fn a_silent_core_does_not_end_the_traffic_poll() {
        let answered = Some(api::CoreTraffic::default());
        // Alive, current, and it answered: take the sample.
        assert_eq!(
            traffic_poll_tick(answered, true, true),
            TrafficPollTick::Sampled(api::CoreTraffic::default())
        );
        // Alive, current, and it did not answer. The tick the phone used to die on.
        assert_eq!(traffic_poll_tick(None, true, true), TrafficPollTick::Silent);
        // A core the app no longer believes is connected ends it, answer or no answer.
        assert_eq!(
            traffic_poll_tick(answered, false, true),
            TrafficPollTick::Stop
        );
        assert_eq!(traffic_poll_tick(None, false, true), TrafficPollTick::Stop);
        // And so does a restart, which is what stops two loops writing one set of signals. The
        // sample a superseded loop brings back is dropped rather than written.
        assert_eq!(
            traffic_poll_tick(answered, true, false),
            TrafficPollTick::Stop
        );
        assert_eq!(traffic_poll_tick(None, true, false), TrafficPollTick::Stop);
    }

    #[test]
    fn data_amount_walks_the_binary_scale() {
        assert_eq!(format_data_amount(512), "512 B");
        assert_eq!(format_data_amount(2_048), "2.0 KiB");
        assert_eq!(format_data_rate(2_048), "2.0 KiB/s");
        assert_eq!(format_data_amount(5 * 1024 * 1024 * 1024), "5.0 GiB");
    }

    #[test]
    fn a_zero_latency_reads_as_a_timeout_not_zero_ms() {
        assert_eq!(
            format_latency(Some(0), None),
            ("超时".to_owned(), Tint::Danger)
        );
        assert_eq!(
            format_latency(Some(80), None),
            ("80 ms".to_owned(), Tint::Success)
        );
        assert_eq!(
            format_latency(None, Some("refused")),
            ("失败".to_owned(), Tint::Danger)
        );
    }

    #[test]
    fn only_a_missing_core_escalates_to_danger() {
        assert_eq!(core_tint(true, "stopped"), Tint::Success);
        assert_eq!(core_tint(false, "stopped"), Tint::Warning);
        assert_eq!(core_tint(false, "unavailable"), Tint::Danger);
    }

    #[test]
    fn a_subscription_label_keeps_a_host_and_drops_credentials() {
        assert_eq!(
            source_label("https://user:pass@example.test/sub?token=1"),
            "https://example.test"
        );
        // Pasted node links have no host to name them by.
        assert_eq!(source_label("ss://a:b@host.test:8388#one"), "本地内容");
    }

    #[test]
    fn two_providers_sharing_a_tag_stay_distinct() {
        let first = namespace_nodes(1, one_node());
        let second = namespace_nodes(2, one_node());
        // The parser slugifies the fragment, so both providers hand back the same tag,
        // which is exactly the collision the namespace is for.
        assert_eq!(first[0].tag, "subscription-1-edge-1");
        assert_eq!(second[0].tag, "subscription-2-edge-1");
    }

    /// A refresh that returns nothing has to fail rather than empty the subscription: a
    /// provider that went quiet would otherwise take the only usable node list with it.
    #[test]
    fn a_refresh_returning_nothing_leaves_the_nodes_alone() {
        let parsed = parse_one_node();
        let mut subscriptions = vec![Subscription {
            id: 1,
            name: "实验室".to_owned(),
            source: "https://example.test/sub".to_owned(),
            nodes: namespace_nodes(1, parsed.nodes.clone()),
            proxy_server_nameservers: Vec::new(),
            rejected_count: 0,
        }];
        let empty = proxy_core::ParseReport {
            nodes: Vec::new(),
            rejected: vec![proxy_core::ParseIssue {
                line: 1,
                reason: "不支持的协议".to_owned(),
            }],
            proxy_server_nameservers: Vec::new(),
        };
        let reason = apply_subscription_report(&mut subscriptions, 1, empty)
            .expect_err("no nodes must be a failure");
        assert_eq!(reason, "不支持的协议");
        assert_eq!(subscriptions[0].node_count(), 1);

        apply_subscription_report(
            &mut subscriptions,
            1,
            proxy_core::ParseReport {
                nodes: parsed.nodes,
                rejected: Vec::new(),
                proxy_server_nameservers: vec!["223.5.5.5".to_owned()],
            },
        )
        .expect("a good report applies");
        assert_eq!(subscriptions[0].proxy_server_nameservers, ["223.5.5.5"]);
    }

    /// A pulled or hand-edited file can name a subscription that no longer exists. Falling
    /// back is what keeps the app startable; taking the stored id at face value would leave
    /// an empty node list and no way to get one.
    #[test]
    fn a_missing_active_subscription_falls_back_to_the_selected_node() {
        let subscriptions = vec![
            subscription(1, &["subscription-1-A"]),
            subscription(2, &["subscription-2-B"]),
        ];
        assert_eq!(
            resolve_active_subscription_id(&subscriptions, Some(9), "subscription-2-B"),
            Some(2)
        );
        assert_eq!(
            resolve_active_subscription_id(&subscriptions, None, ""),
            Some(1),
            "with nothing remembered, the first is what a user would expect"
        );
        assert_eq!(
            resolve_active_subscription_id(&subscriptions, Some(2), "subscription-2-B"),
            Some(2)
        );
    }

    #[test]
    fn a_selection_that_survives_a_refresh_is_kept() {
        let nodes = vec![node("subscription-1-A"), node("subscription-1-B")];
        assert_eq!(
            select_available_tag(&nodes, "subscription-1-B"),
            "subscription-1-B"
        );
        assert_eq!(
            select_available_tag(&nodes, "subscription-1-gone"),
            "subscription-1-A",
            "a removed node falls back to the first rather than to nothing"
        );
        assert_eq!(select_available_tag(&[], "anything"), "");
    }

    /// Only the namespaced outbounds are pruned. `direct` and a provider's own group names
    /// are real choices that have nothing to do with a node list.
    #[test]
    fn a_stale_outbound_is_dropped_and_a_group_name_is_not() {
        let mut selections = HashMap::from([
            ("proxy".to_owned(), "subscription-1-A".to_owned()),
            ("group".to_owned(), "美国流量".to_owned()),
            ("other".to_owned(), "direct".to_owned()),
        ]);
        prune_stale_group_selections(&mut selections, &["subscription-2-B".to_owned()]);
        assert_eq!(
            selections,
            HashMap::from([
                ("group".to_owned(), "美国流量".to_owned()),
                ("other".to_owned(), "direct".to_owned()),
            ])
        );
    }

    #[test]
    fn the_log_filters_partition_the_buffer() {
        let entries = vec![
            raw(1, "level info"),
            routed(2, RouteDecision::Proxy, "api.example.com", "proxy"),
            routed(3, RouteDecision::Direct, "lan.local", "direct"),
            routed(4, RouteDecision::Block, "ads.example.com", "block"),
        ];
        assert_eq!(
            visible_log_entries(&entries, LogFilter::Routes, "").len(),
            3
        );
        assert_eq!(visible_log_entries(&entries, LogFilter::Raw, "").len(), 1);
        assert_eq!(visible_log_entries(&entries, LogFilter::Proxy, "").len(), 1);
        // Newest first, so the console opens on the last thing that happened.
        assert_eq!(
            visible_log_entries(&entries, LogFilter::Routes, "")[0].sequence,
            4
        );
        // A search reaches the host, not the English message.
        assert_eq!(
            visible_log_entries(&entries, LogFilter::Routes, "api.example").len(),
            1
        );
        assert!(visible_log_entries(&entries, LogFilter::Routes, "nothing").is_empty());
    }

    /// Counting sequences rather than the buffer's length is what keeps the trim at 500 rows
    /// from reporting fewer missed entries than there were.
    #[test]
    fn missed_rows_are_counted_by_sequence_not_length() {
        let entries = vec![raw(10, "a"), raw(11, "b"), raw(12, "c")];
        assert_eq!(log_entries_newer_than(&entries, 11), 1);
        assert_eq!(log_entries_newer_than(&entries, 12), 0);
        assert_eq!(log_entries_newer_than(&entries, 0), 3);
    }

    #[test]
    fn the_chain_lists_hops_but_not_the_exit() {
        let detail = route(RouteDecision::Proxy, "example.com");
        let mut detail = detail;
        detail.outbound_chain = vec!["代理出口".to_owned(), "出口节点".to_owned()];
        detail.outbound_tag = "出口节点".to_owned();
        assert_eq!(route_chain_hops(&detail), ["代理出口"]);
    }

    /// What reaches the core is not what the list shows. A script that took over owns the
    /// route section, and a process rule the OS cannot report is a rule the user believes is
    /// working, so both come out of the request.
    #[test]
    fn the_request_drops_rules_the_core_cannot_honour() {
        let rules = vec![
            rule(CustomRuleMatch::DomainSuffix, "a.test"),
            rule(CustomRuleMatch::ProcessName, "Telegram"),
        ];
        assert_eq!(
            connection_custom_rules(false, "", rules.clone(), true).len(),
            2,
            "everything applies where process rules work"
        );
        assert_eq!(
            connection_custom_rules(false, "", rules.clone(), false)
                .iter()
                .map(|rule| rule.match_type)
                .collect::<Vec<_>>(),
            vec![CustomRuleMatch::DomainSuffix],
        );
        assert!(
            connection_custom_rules(true, "function main(c) { return c; }", rules.clone(), true)
                .is_empty(),
            "a live script owns the route section"
        );
        assert_eq!(
            connection_custom_rules(true, "   ", rules, true).len(),
            2,
            "an enabled but empty script applies nothing"
        );
    }

    fn rule(match_type: CustomRuleMatch, value: &str) -> proxy_core::CustomRule {
        proxy_core::CustomRule {
            id: 1,
            enabled: true,
            match_type,
            value: value.to_owned(),
            action: CustomRuleAction::Proxy,
        }
    }

    /// The headless test cannot assert this from a live app: whether the machine is already
    /// proxied is not the app's to decide, so the wording depends on state the test does not
    /// own. Every branch is here instead.
    #[test]
    fn a_parked_proxy_switch_says_why() {
        let ready = |enabled: bool, supported: bool| {
            SystemProxy::Ready(api::SystemProxyStatus {
                supported,
                enabled,
                detail: "已设置 macOS 系统代理 127.0.0.1:7890".to_owned(),
            })
        };
        assert_eq!(
            SystemProxy::Loading.note(false, false, false),
            "正在读取系统代理状态"
        );
        assert_eq!(
            SystemProxy::Failed("读取失败".to_owned()).note(false, false, false),
            "读取失败"
        );
        assert_eq!(
            ready(false, false).note(true, false, false),
            "当前平台不支持系统代理"
        );
        assert_eq!(
            ready(false, true).note(false, false, false),
            "先启动代理，才能开启系统代理"
        );
        // While the core is being started there is nothing to tell the user yet, and the
        // machine's own answer is the honest line.
        assert_eq!(
            ready(false, true).note(false, true, false),
            "已设置 macOS 系统代理 127.0.0.1:7890"
        );
        assert_eq!(
            ready(true, true).note(false, false, false),
            "已设置 macOS 系统代理 127.0.0.1:7890"
        );
        assert_eq!(
            ready(false, true).note(false, false, true),
            "正在应用到系统网络服务"
        );
        assert!(ready(false, false).is_ready());
        assert!(!SystemProxy::Loading.is_ready());
        assert!(!SystemProxy::Loading.is_supported());
        assert!(ready(true, true).is_enabled());
    }

    /// The switch is withheld on a phone and offered wherever there is a setting to change —
    /// including in a browser, which is the case a build flag would have got wrong.
    ///
    /// `is_phone` is an argument precisely so this can run here: `cfg!` in the assertion would
    /// read the test binary's platform, and a desktop suite could never see a phone's answer.
    #[test]
    fn the_proxy_switch_is_offered_where_a_proxy_can_be_set() {
        let ready = |supported: bool| {
            SystemProxy::Ready(api::SystemProxyStatus {
                supported,
                enabled: false,
                detail: "未启用系统代理".to_owned(),
            })
        };
        // A phone: no per-app proxy exists, so no row, whatever the read says. Withheld while
        // `Loading` too — that is the state at boot, and a row drawn then removed one read
        // later is a card that reshapes itself for no reason.
        for status in [
            SystemProxy::Loading,
            SystemProxy::Failed("读取失败".to_owned()),
            ready(true),
            ready(false),
        ] {
            assert!(
                !system_proxy_offered(&status, true),
                "a phone was offered a system proxy it cannot set: {status:?}"
            );
        }
        // A desktop that can: drawn, and drawn while the read is still outstanding, so the
        // row arrives with the card rather than a frame later.
        assert!(system_proxy_offered(&SystemProxy::Loading, false));
        assert!(system_proxy_offered(&ready(true), false));
        // A failure still draws, because the row's content *is* the failure.
        assert!(system_proxy_offered(
            &SystemProxy::Failed("读取失败".to_owned()),
            false
        ));
        // And a platform that answers honestly that it has no such setting is not shown a
        // switch. This is the arm the web channel relies on: the page is wasm, but the answer
        // comes from the server it drives, so a desktop's server says yes here and the row is
        // kept, while a phone's own build never reaches the question at all.
        assert!(!system_proxy_offered(&ready(false), false));
    }

    #[test]
    fn rule_ids_reuse_a_gap_rather_than_growing_forever() {
        let rules = vec![
            proxy_core::CustomRule {
                id: 1,
                enabled: true,
                match_type: CustomRuleMatch::DomainSuffix,
                value: "a.test".to_owned(),
                action: CustomRuleAction::Proxy,
            },
            proxy_core::CustomRule {
                id: 3,
                enabled: true,
                match_type: CustomRuleMatch::DomainSuffix,
                value: "b.test".to_owned(),
                action: CustomRuleAction::Proxy,
            },
        ];
        assert_eq!(next_custom_rule_id(&rules), Some(2));
        assert_eq!(next_dns_override_id(&[]), 1);
        assert_eq!(
            next_dns_override_id(&[proxy_core::DnsOverride {
                id: 4,
                match_type: CustomRuleMatch::DomainSuffix,
                enabled: true,
                domain_suffix: "a.test".to_owned(),
                server: "1.1.1.1".to_owned(),
            }]),
            5
        );
    }

    fn subscription(id: u64, tags: &[&str]) -> Subscription {
        Subscription {
            id,
            name: format!("订阅 {id}"),
            source: format!("https://{id}.test/sub"),
            nodes: tags.iter().map(|tag| node(tag)).collect(),
            proxy_server_nameservers: Vec::new(),
            rejected_count: 0,
        }
    }

    fn node(tag: &str) -> ProxyNode {
        ProxyNode {
            tag: tag.to_owned(),
            name: tag.to_owned(),
            protocol: ProxyProtocol::Vless,
            server: "edge.example.test".to_owned(),
            port: 443,
            auth: proxy_core::ProxyAuth::Uuid {
                uuid: "11111111-1111-1111-1111-111111111111".to_owned(),
                alter_id: None,
                flow: None,
            },
            transport: proxy_core::TransportOptions::default(),
            tls: proxy_core::TlsOptions {
                enabled: true,
                ..Default::default()
            },
            hysteria2: None,
        }
    }

    /// One link, parsed by the real parser, so the node a test hands around has the shape
    /// the app actually gets from a provider.
    fn parse_one_node() -> proxy_core::ParseReport {
        let report = proxy_core::parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@edge.example.com:443?security=tls#Edge",
        );
        assert_eq!(report.nodes.len(), 1, "{:?}", report.rejected);
        report
    }

    fn one_node() -> Vec<ProxyNode> {
        parse_one_node().nodes
    }

    fn raw(sequence: u64, message: &str) -> api::CoreLogEntry {
        api::CoreLogEntry {
            sequence,
            timestamp: "12:00:00".to_owned(),
            level: "info".to_owned(),
            message: message.to_owned(),
            route: None,
        }
    }

    fn route(decision: RouteDecision, host: &str) -> api::RouteLogDetail {
        api::RouteLogDetail {
            decision,
            target: host.to_owned(),
            host: host.to_owned(),
            port: Some(443),
            target_kind: RouteTargetKind::Domain,
            outbound_type: "direct".to_owned(),
            outbound_tag: "direct".to_owned(),
            outbound_chain: Vec::new(),
            source_ip: None,
        }
    }

    fn routed(sequence: u64, decision: RouteDecision, host: &str, _: &str) -> api::CoreLogEntry {
        api::CoreLogEntry {
            sequence,
            timestamp: "12:00:00".to_owned(),
            level: "info".to_owned(),
            message: format!("connection to {host}"),
            route: Some(route(decision, host)),
        }
    }
}

/// The id for a subscription being added: one past the highest in use, so a
/// deleted subscription's namespaced tags are never reused by a new one.
pub fn next_subscription_id(subscriptions: &[Subscription]) -> u64 {
    subscriptions
        .iter()
        .map(|subscription| subscription.id)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// Qualify every node tag with its subscription. Two providers can ship nodes
/// with the same tag, and the core addresses nodes by tag alone.
pub fn namespace_nodes(subscription_id: u64, mut nodes: Vec<ProxyNode>) -> Vec<ProxyNode> {
    for node in &mut nodes {
        node.tag = format!("subscription-{subscription_id}-{}", node.tag);
    }
    nodes
}

/// Fold a fresh parse into the subscription it came from. An empty result is an
/// error naming why, so a provider that went quiet reads as a failure rather
/// than as a subscription that legitimately has no nodes.
pub fn apply_subscription_report(
    subscriptions: &mut [Subscription],
    subscription_id: u64,
    report: ParseReport,
) -> Result<usize, String> {
    if report.nodes.is_empty() {
        return Err(report
            .rejected
            .first()
            .map(|issue| issue.reason.clone())
            .unwrap_or_else(|| "没有找到可用节点".to_string()));
    }
    let subscription = subscriptions
        .iter_mut()
        .find(|subscription| subscription.id == subscription_id)
        .ok_or_else(|| "订阅已不存在".to_string())?;
    apply_report_to_subscription(subscription, report)
}

/// Fold a fresh parse into one already-found subscription. The by-id wrapper above owns
/// the find and its error, so a caller that has already located the row — the store's
/// edit path, which also rewrites name and source in the same pass — can share this
/// without a second search or a second wording for the same not-found case.
pub(crate) fn apply_report_to_subscription(
    subscription: &mut Subscription,
    report: ParseReport,
) -> Result<usize, String> {
    let count = report.nodes.len();
    subscription.nodes = namespace_nodes(subscription.id, report.nodes);
    subscription.proxy_server_nameservers = report.proxy_server_nameservers;
    subscription.rejected_count = report.rejected.len();
    Ok(count)
}

/// The nodes of one subscription. Only the active subscription's nodes reach the
/// core, which is what makes switching subscriptions change the exit.
pub fn subscription_nodes(
    subscriptions: &[Subscription],
    subscription_id: Option<u64>,
) -> Vec<ProxyNode> {
    subscription_id
        .and_then(|id| {
            subscriptions
                .iter()
                .find(|subscription| subscription.id == id)
        })
        .map(|subscription| subscription.nodes.clone())
        .unwrap_or_default()
}

/// Keep a remembered active subscription only while it still exists, then fall
/// back to the one that owns the selected node, then to the first. A pulled
/// snapshot leaves the id unset, and without a fallback the app could never
/// start again.
pub fn resolve_active_subscription_id(
    subscriptions: &[Subscription],
    requested_id: Option<u64>,
    selected_tag: &str,
) -> Option<u64> {
    requested_id
        .filter(|id| {
            subscriptions
                .iter()
                .any(|subscription| subscription.id == *id)
        })
        .or_else(|| {
            subscriptions
                .iter()
                .find(|subscription| {
                    subscription
                        .nodes
                        .iter()
                        .any(|node| node.tag == selected_tag)
                })
                .map(|subscription| subscription.id)
        })
        .or_else(|| subscriptions.first().map(|subscription| subscription.id))
}

/// The tag to select: what was asked for if it still exists, else the first.
pub fn select_available_tag(nodes: &[ProxyNode], requested_tag: &str) -> String {
    if nodes.iter().any(|node| node.tag == requested_tag) {
        requested_tag.to_owned()
    } else {
        nodes
            .first()
            .map(|node| node.tag.clone())
            .unwrap_or_default()
    }
}

/// Drop remembered proxy-group selections whose outbound no longer exists.
/// Refreshing or deleting a subscription rewrites namespaced tags, and a stale
/// outbound would otherwise ride along in every later request while the list
/// showed a defaulted choice. Choices that are not subscription nodes (built-in
/// group names, `direct`) are left alone.
pub fn prune_stale_group_selections(
    selections: &mut HashMap<String, String>,
    live_tags: &[String],
) {
    selections.retain(|_, outbound| {
        !outbound.starts_with("subscription-") || live_tags.iter().any(|tag| tag == outbound)
    });
}

pub fn all_live_node_tags(subscriptions: &[Subscription]) -> Vec<String> {
    subscriptions
        .iter()
        .flat_map(|subscription| subscription.nodes.iter())
        .map(|node| node.tag.clone())
        .collect()
}

/// Keep the built-in `proxy` group's remembered choice in step with the chosen node.
///
/// The two are one decision written in two places, and the engine reads the second one last:
/// `build_singbox_config` sets the `proxy` selector's `default` from `selected_tag`, and
/// `apply_proxy_group_selections` then overwrites it with `group_selections["proxy"]`. A pick
/// that moved only the first left the config pointing at the node the user had just replaced —
/// the list showed the new node, the core kept dialing the old one, and nothing said so.
pub fn sync_proxy_group_selection(selections: &mut HashMap<String, String>, selected_tag: &str) {
    if selected_tag.is_empty() {
        selections.remove("proxy");
    } else {
        selections.insert("proxy".to_owned(), selected_tag.to_owned());
    }
}

/// How a proxy group picks, in the words a user reads rather than the engine's.
pub fn proxy_group_kind_label(kind: ProxyGroupKind) -> &'static str {
    match kind {
        ProxyGroupKind::Selector => "手动选择",
        ProxyGroupKind::UrlTest => "自动测速",
    }
}

/// What an outbound is called where it is shown. A member that is not one of the subscription's
/// nodes is one of the engine's own outbounds, and naming those is the point: `direct` in a
/// list reads as a broken node unless it says 直连.
pub fn outbound_display_name(tag: &str, nodes: &[ProxyNode]) -> String {
    nodes
        .iter()
        .find(|node| node.tag == tag)
        .map(|node| node.name.clone())
        .unwrap_or_else(|| match tag {
            "direct" => "直连".to_owned(),
            "block" => "拦截".to_owned(),
            other => other.to_owned(),
        })
}

/// One entry of a group's member list: a node, or a bare outbound (another group, `direct`,
/// `block`) that has no node behind it and so no protocol, address or measurement.
#[derive(Debug, Clone, PartialEq)]
pub struct ProxyGroupMember {
    pub tag: String,
    pub node: Option<ProxyNode>,
    pub nested_kind: Option<ProxyGroupKind>,
}

/// Which outbound a group is on: the remembered choice while it still names a member, the
/// config's own default otherwise. A remembered choice that no longer exists is dropped rather
/// than shown, because listing it would claim a selection the core silently ignored.
pub fn group_selected(group: &ProxyGroup, selections: &HashMap<String, String>) -> String {
    selections
        .get(&group.tag)
        .filter(|outbound| group.outbounds.iter().any(|item| item == *outbound))
        .cloned()
        .unwrap_or_else(|| group.selected.clone())
}

/// The groups to list, each with the members the filter leaves and the outbound it is on.
///
/// A group whose members are all filtered out is dropped rather than drawn as a heading over
/// nothing: with a search box in reach, an empty section reads as a broken subscription.
pub fn visible_proxy_groups(
    groups: &[ProxyGroup],
    nodes: &[ProxyNode],
    selections: &HashMap<String, String>,
    latency: &HashMap<String, api::NodeLatency>,
    needle: &str,
) -> Vec<(ProxyGroup, Vec<ProxyGroupMember>, String)> {
    let needle = needle.trim().to_lowercase();
    groups
        .iter()
        .map(|group| {
            let mut members = group_members(group, groups, nodes, &needle);
            sort_group_members(&mut members, latency);
            (group.clone(), members, group_selected(group, selections))
        })
        .filter(|(_, members, _)| !members.is_empty())
        .collect()
}

fn group_members(
    group: &ProxyGroup,
    groups: &[ProxyGroup],
    nodes: &[ProxyNode],
    needle: &str,
) -> Vec<ProxyGroupMember> {
    group
        .outbounds
        .iter()
        .filter_map(|tag| {
            let node = nodes.iter().find(|node| &node.tag == tag).cloned();
            let nested_kind = groups
                .iter()
                .find(|candidate| &candidate.tag == tag)
                .map(|candidate| candidate.kind);
            let haystacks: Vec<String> = match &node {
                Some(node) => vec![
                    node.name.to_lowercase(),
                    node.server.to_lowercase(),
                    format!("{:?}", node.protocol).to_lowercase(),
                    node.protocol.label().to_lowercase(),
                    tag.to_lowercase(),
                ],
                None => vec![tag.to_lowercase()],
            };
            let matches = needle.is_empty() || haystacks.iter().any(|field| field.contains(needle));
            matches.then(|| ProxyGroupMember {
                tag: tag.clone(),
                node,
                nested_kind,
            })
        })
        .collect()
}

/// Measured nodes first, fastest first, then the unmeasured, then the failures. A group of
/// thirty nodes is opened to find one that works, so the ones already known to answer sit at
/// the top and a node that failed a probe is not recommended by being left in the middle.
pub fn sort_group_members(
    members: &mut [ProxyGroupMember],
    latency: &HashMap<String, api::NodeLatency>,
) {
    members.sort_by_key(|member| {
        member
            .node
            .as_ref()
            .and_then(|node| latency.get(&node.tag))
            .map(|result| match result.latency_ms {
                Some(latency) => (0, latency),
                None => (2, u64::MAX),
            })
            .unwrap_or((1, u64::MAX))
    });
}

/// Whether a group's choice can be moved by a press. An `urltest` group picks its own member
/// by measuring it; offering it as a list of buttons would let the user make a selection the
/// engine overrules within its check interval.
pub const fn group_is_selectable(kind: ProxyGroupKind) -> bool {
    matches!(kind, ProxyGroupKind::Selector)
}

/// A subscription's display name when the user did not give one: the URL's
/// scheme and host, with credentials stripped, or a label for pasted content.
pub fn source_label(source: &str) -> String {
    let trimmed = source.trim();
    if let Some((scheme, remainder)) = trimmed.split_once("://") {
        if matches!(scheme, "http" | "https") {
            let authority = remainder.split(['/', '?', '#']).next().unwrap_or(remainder);
            let host = authority.rsplit('@').next().unwrap_or(authority);
            return format!("{scheme}://{host}");
        }
    }
    "本地内容".to_string()
}

/// How a custom rule matches. Labels come from the domain rather than the page,
/// so the list, the editor and the log agree on the wording.
pub fn custom_rule_match_label(match_type: CustomRuleMatch) -> &'static str {
    match match_type {
        CustomRuleMatch::Domain => "精确域名",
        CustomRuleMatch::DomainSuffix => "域名后缀",
        CustomRuleMatch::DomainKeyword => "域名关键字",
        CustomRuleMatch::IpCidr => "IP CIDR",
        CustomRuleMatch::ProcessName => "进程名",
        CustomRuleMatch::ProcessPath => "进程路径",
    }
}

/// A rule's refusal, in the language on screen.
///
/// An exhaustive `match` over the variants rather than a lookup of `error.to_string()`, and the
/// reason is the two variants that interpolate a limit — the byte cap and the rule cap. No table key
/// can hold a finished sentence with a number inside it, so translating those by lookup would
/// return Chinese for exactly the two a reader meets when the profile is nearly full, which is the
/// least likely place to notice. Here the compiler refuses to build until a new variant is named,
/// and the templated two carry their hole through `fill_at` like any other composed sentence, with
/// the number taken from the constant that enforces it rather than from a copy of it.
///
/// Pure, and taking the language, because `proxy_core` answers in Chinese and knows nothing of
/// this app's languages; this is this app's own reading of those words.
pub fn rule_error_message(
    error: &proxy_core::CustomRuleValidationError,
    lang: crate::i18n::Lang,
) -> String {
    use proxy_core::CustomRuleValidationError as E;
    match error {
        E::Empty => crate::i18n::translate(lang, "规则内容不能为空"),
        E::TooLong => crate::i18n::fill_at(
            lang,
            "规则内容不能超过 {} 字节",
            &[&proxy_core::MAX_CUSTOM_RULE_VALUE_BYTES],
        ),
        E::InvalidDomain => crate::i18n::translate(lang, "域名格式无效"),
        E::InvalidDomainKeyword => {
            crate::i18n::translate(lang, "域名关键字不能包含空白、路径或 URL scheme")
        }
        E::InvalidCidr => crate::i18n::translate(
            lang,
            "CIDR 格式无效，请输入类似 192.168.0.0/16 或 2001:db8::/32",
        ),
        E::InvalidProcessName => {
            crate::i18n::translate(lang, "进程名不能为空或包含控制字符，请直接填进程名（如 Telegram）")
        }
        E::InvalidProcessPath => crate::i18n::translate(
            lang,
            "进程路径必须是绝对路径，如 /Applications/Telegram.app/Contents/MacOS/Telegram 或 C:\\Program Files\\Telegram\\Telegram.exe",
        ),
        E::TooManyRules => {
            crate::i18n::fill_at(lang, "自定义规则不能超过 {} 条", &[&proxy_core::MAX_CUSTOM_RULES])
        }
        E::InvalidId => crate::i18n::translate(lang, "规则 ID 必须唯一且不能为 0"),
        E::Duplicate => crate::i18n::translate(lang, "已存在相同的匹配规则"),
    }
}

/// The example shown in the rule's value field, which is what teaches the
/// expected form without a paragraph of explanation.
pub fn custom_rule_placeholder(match_type: CustomRuleMatch) -> &'static str {
    match match_type {
        CustomRuleMatch::Domain => "api.example.com",
        CustomRuleMatch::DomainSuffix => "example.com",
        CustomRuleMatch::DomainKeyword => "google",
        CustomRuleMatch::IpCidr => "203.0.113.0/24",
        CustomRuleMatch::ProcessName => "Telegram",
        CustomRuleMatch::ProcessPath => "/Applications/Telegram.app/Contents/MacOS/Telegram",
    }
}

pub fn custom_rule_action_label(action: CustomRuleAction) -> &'static str {
    match action {
        CustomRuleAction::Direct => "直连",
        CustomRuleAction::Proxy => "代理",
        CustomRuleAction::Block => "拦截",
    }
}

/// Whether a rule of this kind can ever match here. Process rules need the OS to report
/// the owning process of a connection, which iOS and Android cannot; a rule that can only
/// sit unused is hidden rather than listed as dead weight. `process_rules_supported` comes
/// from the caller, so this stays a pure function a test can drive without an engine.
pub fn custom_rule_available(match_type: CustomRuleMatch, process_rules_supported: bool) -> bool {
    match match_type {
        CustomRuleMatch::ProcessName | CustomRuleMatch::ProcessPath => process_rules_supported,
        _ => true,
    }
}

/// The status family a rule's action belongs to. A rule's action and a log entry's decision
/// are the same three outcomes, so they wear the same three colors: the list, the editor and
/// the console then read as one vocabulary.
pub fn custom_rule_action_tint(action: CustomRuleAction) -> Tint {
    match action {
        CustomRuleAction::Direct => Tint::Info,
        CustomRuleAction::Proxy => Tint::Success,
        CustomRuleAction::Block => Tint::Danger,
    }
}

/// Where a routed connection went. These three words are the whole point of the
/// log page, so they must match the wording used by the rules.
pub fn route_decision_label(decision: RouteDecision) -> &'static str {
    match decision {
        RouteDecision::Direct => "直连",
        RouteDecision::Proxy => "代理",
        RouteDecision::Block => "拦截",
    }
}

pub fn route_decision_tint(decision: RouteDecision) -> Tint {
    match decision {
        RouteDecision::Direct => Tint::Info,
        RouteDecision::Proxy => Tint::Success,
        RouteDecision::Block => Tint::Danger,
    }
}

pub fn route_target_kind_label(kind: RouteTargetKind) -> &'static str {
    match kind {
        RouteTargetKind::Domain => "域名",
        RouteTargetKind::Ip => "IP",
    }
}

/// What the log page shows. `Routes` and `Raw` split the buffer by whether the core said
/// where a connection went; the other three are the decisions themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFilter {
    Routes,
    Direct,
    Proxy,
    Block,
    Raw,
}

impl LogFilter {
    pub fn label(self) -> &'static str {
        match self {
            LogFilter::Routes => "全部路由",
            LogFilter::Direct => "直连",
            LogFilter::Proxy => "代理",
            LogFilter::Block => "拦截",
            LogFilter::Raw => "内核日志",
        }
    }

    pub const ALL: [LogFilter; 5] = [
        LogFilter::Routes,
        LogFilter::Proxy,
        LogFilter::Direct,
        LogFilter::Block,
        LogFilter::Raw,
    ];
}

pub fn log_matches_filter(entry: &api::CoreLogEntry, filter: LogFilter) -> bool {
    match filter {
        LogFilter::Routes => entry.route.is_some(),
        LogFilter::Raw => entry.route.is_none(),
        LogFilter::Direct => decision_of(entry) == Some(RouteDecision::Direct),
        LogFilter::Proxy => decision_of(entry) == Some(RouteDecision::Proxy),
        LogFilter::Block => decision_of(entry) == Some(RouteDecision::Block),
    }
}

fn decision_of(entry: &api::CoreLogEntry) -> Option<RouteDecision> {
    entry.route.as_ref().map(|route| route.decision)
}

/// Whether a search finds this row. The host, the exit and the chain are searched as well as
/// the message, because "telegram" is what a user types and it appears in the host, not the
/// English log line.
pub fn log_matches_search(entry: &api::CoreLogEntry, query: &str) -> bool {
    if query.is_empty() || entry.message.to_ascii_lowercase().contains(query) {
        return true;
    }
    entry.route.as_ref().is_some_and(|route| {
        route.host.to_ascii_lowercase().contains(query)
            || route.outbound_tag.to_ascii_lowercase().contains(query)
            || route.outbound_type.to_ascii_lowercase().contains(query)
            || route
                .source_ip
                .as_ref()
                .is_some_and(|ip| ip.to_ascii_lowercase().contains(query))
            || route
                .outbound_chain
                .iter()
                .any(|tag| tag.to_ascii_lowercase().contains(query))
    })
}

/// Newest first: the console reads down from the most recent connection, and a reader who
/// arrives wants the last thing that happened rather than the oldest row still in the buffer.
pub fn visible_log_entries(
    stored: &[api::CoreLogEntry],
    filter: LogFilter,
    query: &str,
) -> Vec<api::CoreLogEntry> {
    stored
        .iter()
        .rev()
        .filter(|entry| log_matches_filter(entry, filter))
        .filter(|entry| log_matches_search(entry, query))
        .cloned()
        .collect()
}

/// How many rows arrived since `previous`. Counting sequences rather than the buffer's
/// length keeps the trim at 500 rows from under-reporting what a reader who scrolled away has
/// missed.
pub fn log_entries_newer_than(entries: &[api::CoreLogEntry], previous: u64) -> usize {
    entries
        .iter()
        .filter(|entry| entry.sequence > previous)
        .count()
}

/// The hops a connection took before its exit. The core reports the chain, never a rule name,
/// so the page lists the real group hops rather than guessing at a rule; the exit itself is
/// shown in its own column, so it is dropped here to avoid saying it twice.
pub fn route_chain_hops(route: &api::RouteLogDetail) -> Vec<String> {
    route
        .outbound_chain
        .iter()
        .filter(|tag| tag.as_str() != route.outbound_tag.as_str())
        .cloned()
        .collect()
}

/// The rules a connection should be built with.
///
/// Two reductions, both of which change what the core does:
///
/// - A config script that is on and non-empty owns the whole route section, so the app's own
///   rules are dropped rather than layered under it. Sending both would have the script and
///   the list argue about the same connection.
/// - A process rule can only match where the OS reports the owning process. Sending one that
///   cannot match is not harmless on a platform that ignores the field: it is a rule the user
///   believes is working.
pub fn connection_custom_rules(
    config_script_enabled: bool,
    config_script: &str,
    custom_rules: Vec<proxy_core::CustomRule>,
    process_rules_supported: bool,
) -> Vec<proxy_core::CustomRule> {
    if config_script_enabled && !config_script.trim().is_empty() {
        return Vec::new();
    }
    custom_rules
        .into_iter()
        .filter(|rule| custom_rule_available(rule.match_type, process_rules_supported))
        .collect()
}

/// What the backend says about the operating system's proxy setting.
///
/// Read rather than remembered: the OS proxy changes underneath the app whenever the core
/// goes down, and a switch holding a remembered value would tell the user their traffic was
/// proxied when the port behind it had already closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemProxy {
    /// Not read yet.
    Loading,
    Ready(api::SystemProxyStatus),
    /// The read itself failed, with the reason.
    Failed(String),
}

impl SystemProxy {
    /// The line under the switch: what the setting is, and when it cannot be changed, why
    /// not. A parked switch with no reason reads as a broken control.
    ///
    /// No phone reaches this: `is_offered` withholds the row there, so this never has to
    /// explain a platform that has no setting to change. It used to carry an Android line for
    /// a row that was drawn and parked, which is the design this replaced.
    pub fn note(&self, core_running: bool, core_action_busy: bool, setting_busy: bool) -> String {
        if setting_busy {
            return "正在应用到系统网络服务".to_owned();
        }
        match self {
            SystemProxy::Loading => "正在读取系统代理状态".to_owned(),
            SystemProxy::Failed(error) => error.clone(),
            SystemProxy::Ready(status) => {
                if !status.supported {
                    return "当前平台不支持系统代理".to_owned();
                }
                // The machine's own words, except for the one case the user can act on:
                // turning this on with nothing behind the port sends the machine's traffic to
                // a closed listener.
                if status.enabled || core_running || core_action_busy {
                    return status.detail.clone();
                }
                "先启动代理，才能开启系统代理".to_owned()
            }
        }
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self, SystemProxy::Ready(status) if status.enabled)
    }

    /// Whether the switch has an answer to act on. Unread and unreadable both park it, since
    /// writing a setting whose state is unknown can leave the machine misconfigured.
    pub fn is_ready(&self) -> bool {
        matches!(self, SystemProxy::Ready(_))
    }

    /// Whether the platform can be pointed at the port at all.
    pub fn is_supported(&self) -> bool {
        matches!(self, SystemProxy::Ready(status) if status.supported)
    }

    /// Whether to draw the switch, on this binary's own platform. See
    /// [`system_proxy_offered`], which holds the reasoning and takes the platform as an
    /// argument so a desktop test binary can assert the phone's answer too.
    pub fn is_offered(&self) -> bool {
        system_proxy_offered(self, is_phone())
    }
}

/// Whether this build runs where the operating system hands traffic to the app that asked for
/// it, rather than to a setting the app can edit.
///
/// Named for the platform rather than for either rule that reads it, but deliberately *not*
/// shared between them: `process_rules_supported` keeps its own `cfg!` because it is about a
/// phone's inability to report a process, which is a different fact from a phone having no
/// per-app proxy. They happen to hold of the same two systems; neither should move when the
/// other is corrected.
pub const fn is_phone() -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
}

/// Whether a stored "use TUN" preference should make this build run the desktop's privileged
/// pre-flight before starting the core.
///
/// On a phone TUN is not a preference the user holds. `VpnService` hands the app its one
/// interface the moment the tunnel is approved, and `toggle_native_core` sets `request.tun`
/// itself because a loopback listener alone would route nothing on Android. Asking is
/// therefore not merely pointless there, it is fatal: the pre-flight exists to raise a
/// privileged helper that no phone has, so `prepare_native_tun_mode` answers that platform with
/// an error, and a press of 启动代理 then fails with 准备 TUN 权限失败，内核未启动 — a message
/// naming a switch whose state the phone's interface would have ignored regardless. The core
/// never starts, from a preference the screen no longer even shows.
///
/// A profile carried in from a desktop reaches the same code, which is why this is decided
/// where the decision is made rather than by hiding the row: a synced `tun_enabled: true`
/// would otherwise strand the phone the same way with nothing on screen to blame.
///
/// `is_phone` arrives as an argument for the reason [`update_channel_label`] gives: `cfg!` is
/// fixed by the binary that runs the test, so a phone's answer could never be asserted here.
pub const fn asks_for_tun_helper(requested: bool, is_phone: bool) -> bool {
    requested && !is_phone
}

/// Whether 总览 should draw the system-proxy switch.
///
/// A phone has no per-app proxy setting for the app to point at the core: its routes belong
/// to whichever `VpnService` is up, and that is this app's own tunnel. The row would have
/// nothing to change and nothing to report, so it is withheld rather than drawn parked with a
/// line explaining why it cannot be used — the same choice [`process_rules_supported`] makes
/// about a match kind a phone cannot evaluate. Withheld before the read rather than after it:
/// the answer about a phone is known the moment the binary starts, and waiting for the read
/// would draw the row for a frame at boot and then take it away.
///
/// Everywhere else the backend's answer decides, which is what keeps the web channel working.
/// Its page is wasm, where the native half reports `supported: false` because a browser
/// cannot set a proxy — but the proxy this switch changes belongs to the machine running the
/// *server*, which is usually a desktop. So the page asks rather than assumes, and a `cfg!`
/// on the wasm target would be the wrong check: it would hide a working control from a
/// browser driving a Linux box, including one opened on a phone.
///
/// A `Failed` read still draws, because there the failure is the information the row carries.
///
/// `is_phone` arrives as an argument rather than being read here for the reason
/// [`update_channel_label`] gives for the same shape: `cfg!` is fixed by the binary that runs
/// the test, so a phone's answer could otherwise never be asserted.
pub fn system_proxy_offered(status: &SystemProxy, is_phone: bool) -> bool {
    if is_phone {
        return false;
    }
    match status {
        SystemProxy::Loading => true,
        SystemProxy::Failed(_) => true,
        SystemProxy::Ready(status) => status.supported,
    }
}

/// What the launch-time restore decided, before any of it touches the core.
///
/// One decision, four inputs, so the whole question is answerable in a unit test without a
/// store, a profile on disk or a window: should this launch start the core by itself, and
/// should it then point the system proxy back at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOnLogin {
    /// The user has not asked for it, or the core is already running.
    Off,
    /// The last session left TUN on. Restoring would need the privileged helper's
    /// authorization prompt, which at login nobody is there to answer, so the restore stands
    /// down and says why instead of hanging on a dialog no one sees.
    SkippedTun,
    /// Start the core; `restore_system_proxy` says whether the system proxy follows.
    Start { restore_system_proxy: bool },
}

/// Decide the launch-time restore from the stored facts.
///
/// `connected` matters as much as the switch: a launch over a core that is already running
/// (a second instance, a relaunch after a crash mid-session) must not start a second one or
/// re-apply anything.
///
/// `tun_enabled` is read from the stored profile rather than from a request because the
/// request is built from it: if TUN is on, the start this function authorises would need the
/// helper's prompt, and a prompt at login is a dialog in front of a user who is not there.
pub const fn restore_on_login_decision(
    restore_on_login: bool,
    connected: bool,
    tun_enabled: bool,
    restore_system_proxy: bool,
) -> RestoreOnLogin {
    if !restore_on_login || connected {
        return RestoreOnLogin::Off;
    }
    if tun_enabled {
        return RestoreOnLogin::SkippedTun;
    }
    RestoreOnLogin::Start {
        restore_system_proxy,
    }
}

/// How long to wait before each retry of a failed restore-on-login start.
///
/// A login launch races the network: the machine is up, the interface may not be. The first
/// retry comes quickly, because a slow DHCP answer is the common failure; the last comes
/// late, because a machine that takes minutes to reach the network still gets its proxy.
/// Four attempts in total — one immediate plus the three retries below: enough to outlast a
/// boot, short enough that a genuinely broken config does not keep retrying for ten minutes.
pub const RESTORE_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(20),
    std::time::Duration::from_secs(60),
];

/// The first id missing from the list, so a delete followed by an add does not hand out an
/// id a log row still refers to.
pub fn next_custom_rule_id(rules: &[proxy_core::CustomRule]) -> Option<u64> {
    (1..=(rules.len() as u64 + 1)).find(|id| rules.iter().all(|rule| rule.id != *id))
}

/// The same for the DNS overrides, which are numbered separately: a rule and an override
/// sharing an id is harmless because they are never looked up together.
pub fn next_dns_override_id(overrides: &[proxy_core::DnsOverride]) -> u64 {
    overrides.iter().map(|item| item.id).max().unwrap_or(0) + 1
}

/// Whether this build can match on the owning process. iOS and Android cannot report it,
/// so the option is withheld rather than offered dead.
pub const fn process_rules_supported() -> bool {
    !cfg!(any(target_os = "android", target_os = "ios"))
}

/// Whether this build installs an update by handing the package to Android's own
/// installer instead of replacing itself.
///
/// A desktop swaps its own files and restarts; a phone downloads the release's
/// APK, verifies it, and opens the system installer, which is the only thing on
/// Android that may install a package — so there is nothing to swap and no
/// restart to run. The browser is neither: it keeps the release-page link.
/// Named for the platform rather than for either caller, for the reason
/// [`update_channel_label`] gives: `cfg!` is fixed by the binary that runs the
/// test, so the rule lives here where a desktop test binary can drive it.
pub const fn update_installs_through_system() -> bool {
    cfg!(target_os = "android")
}

/// The core's version, or the words that say there isn't one.
///
/// Shared by the about card and the diagnostic text so the two can never disagree about
/// whether the version is known.
pub fn core_version_label(core_version: Option<&str>) -> String {
    match core_version {
        Some(version) => version.to_owned(),
        None => "未检测到版本".to_owned(),
    }
}

/// The line under the app's name: which build of the app, which core, which platform.
///
/// The three facts a bug report opens with, in the order anyone reading it needs them.
///
/// `sing-box` and `v` are the product's and the version's own spellings and stay put; only 未就绪
/// is this app's word, so it is the one piece looked up. Translating the finished line instead
/// would miss — no row can hold a version number.
pub fn about_build_label(
    app_version: &str,
    core_version: Option<&str>,
    platform: &str,
    lang: crate::i18n::Lang,
) -> String {
    let core = match core_version {
        Some(version) => format!("sing-box {version}"),
        None => format!("sing-box {}", crate::i18n::translate(lang, "未就绪")),
    };
    format!("v{app_version} · {core} · {platform}")
}

/// Which release channel this build belongs to, in the words the update check
/// classifies on.
///
/// A free function taking the two facts rather than reading them, because the whole
/// value of it is that its three answers are the vocabulary
/// `proxy_core::ReleaseKind::from_platform` understands, and that pairing can
/// only be pinned by a test that can reach all three arms. `cfg!(target_arch)` and
/// NSH's `is_desktop()` cannot both be true in one test binary, so they arrive as
/// arguments and [`crate::store::AppStore::platform_label`] supplies them.
///
/// `is_web` wins outright: NSH's `is_desktop()` reports true for a browser on a
/// desktop idiom, and a page is updated by replacing the server that serves it, never
/// by installing a desktop archive on the machine that merely opened the tab.
pub const fn update_channel_label(is_web: bool, is_desktop: bool) -> &'static str {
    if is_web {
        "Web Control"
    } else if is_desktop {
        "Desktop"
    } else {
        "Mobile"
    }
}

/// Everything the diagnostic text reports, read off the store in one go.
///
/// A struct rather than ten arguments: the report is assembled once, from signals, and a
/// list of fields says what it covers better than a call site that runs past the edge of
/// the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticFacts {
    pub app_version: String,
    pub platform: String,
    pub core_state: String,
    pub core_version: Option<String>,
    pub tunnel_mode: TunnelMode,
    pub tun_enabled: bool,
    pub allow_lan: bool,
    pub node_count: usize,
    pub subscription_count: usize,
    pub rule_count: usize,
    pub dns_count: usize,
}

/// The plain text to paste into a bug report.
///
/// Every line mirrors something the screens already show — nothing here is invented or
/// measured on the spot, so the text cannot claim a state the app has not reported. The
/// core's raw state string travels beside its label because a developer reading the report
/// wants `unavailable`, not `内核不可用`.
pub fn diagnostic_report(facts: &DiagnosticFacts) -> String {
    format!(
        "Kitty Pro 诊断信息\n\
         界面平台: {platform}\n\
         内核状态: {state_label} ({core_state})\n\
         内核版本: {core_version}\n\
         分流模式: {mode}\n\
         TUN: {tun} · 局域网: {lan} ({endpoint})\n\
         节点: {node_count} · 订阅: {subscription_count}\n\
         自定义规则: {rule_count} · 专用 DNS: {dns_count}",
        platform = facts.platform,
        state_label = core_state_label(&facts.core_state),
        core_state = facts.core_state,
        core_version = core_version_label(facts.core_version.as_deref()),
        mode = mode_label(facts.tunnel_mode),
        tun = if facts.tun_enabled {
            "开启"
        } else {
            "关闭"
        },
        lan = if facts.allow_lan { "开启" } else { "关闭" },
        endpoint = proxy_port_label(facts.allow_lan, crate::i18n::Lang::Chinese),
        node_count = facts.node_count,
        subscription_count = facts.subscription_count,
        rule_count = facts.rule_count,
        dns_count = facts.dns_count,
    )
}

/// A card of the settings page, named by what it holds rather than by its heading.
///
/// The search filters by card and not by row: a page that hid half of a card reads as a
/// broken layout, and the card is the unit a user chose to look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Appearance,
    Mode,
    Scope,
    EasyTier,
    Session,
    Sync,
    Updates,
    Script,
    About,
}

impl SettingsSection {
    /// Every card, in the order the page draws them.
    ///
    /// The one list: `visible_settings_sections` filters it and a test compares its length
    /// against the whole page, so a card cannot be added to the page and forgotten by the search
    /// (or the other way round, which reads as a card that never appears).
    pub const ALL: [SettingsSection; 9] = [
        SettingsSection::Appearance,
        SettingsSection::Mode,
        SettingsSection::Scope,
        SettingsSection::EasyTier,
        SettingsSection::Session,
        SettingsSection::Sync,
        SettingsSection::Updates,
        SettingsSection::Script,
        SettingsSection::About,
    ];

    /// Whether this card has any row on a platform that can or cannot offer a login item.
    ///
    /// A card is a heading over rows, and a heading over nothing is what a phone was being
    /// shown: 启动与终端 drew its title above a login-item switch that `is_supported` had
    /// correctly refused to draw, because a phone has no login item to write. Withholding the
    /// card follows the rule that row already states — a control that cannot be acted on is
    /// worse than no control — and a title that cannot be honoured is worse than no title.
    ///
    /// The login item arrives as an argument rather than being read from
    /// `crate::autostart::SUPPORTED` here, for the reason [`update_channel_label`] gives for
    /// the same shape: `cfg!` is fixed by the binary that runs the test, so another platform's
    /// page could never be asserted. [`SettingsSection::visible`] is the entry point that
    /// supplies it.
    pub const fn available(self, login_item_supported: bool, easy_tier_supported: bool) -> bool {
        match self {
            // `autostart::SUPPORTED` rather than `!is_phone()`: this card holds the login item
            // and nothing else, and that flag is what the row itself already obeys. The two are
            // not the same set — the web build is no phone and has no login item either — and
            // gating on the platform would have rebuilt this bug one target over, as an empty
            // card on the page a browser shows.
            SettingsSection::Session => login_item_supported,
            SettingsSection::EasyTier => easy_tier_supported,
            SettingsSection::Appearance
            | SettingsSection::Mode
            | SettingsSection::Scope
            | SettingsSection::Sync
            | SettingsSection::Updates
            | SettingsSection::Script
            | SettingsSection::About => true,
        }
    }

    /// The words this card answers to, in the page's own vocabulary plus the English a user
    /// may type when the Chinese term is on the tip of their tongue.
    ///
    /// A substring table rather than a search index: the page has eight cards, and the
    /// cheapest honest rule is whether the typed word appears among the card's names.
    const fn keywords(self, is_phone: bool) -> &'static str {
        match self {
            SettingsSection::Appearance => "外观 深色 浅色 主题 语言 配色 appearance 简体中文",
            SettingsSection::Mode => "流量走向 分流 模式 规则模式 全局模式 直连模式 routing",
            // A phone keeps this card — 允许局域网连接 means something there, it is the
            // listener's own bind address — but loses the words for the two things it has no
            // control for anywhere: TUN, which it always runs and never chooses, and the system
            // proxy, for which a phone has no setting (see `system_proxy_offered`). 权限 goes
            // with TUN, whose administrator prompt is where that word came from. Surfacing a
            // card for a control the card does not draw is the mistake this rule prevents.
            //
            // On a desktop those last two words have never named a row *in this card* either —
            // 系统代理 is drawn on 总览 — so the desktop list was already looser than the page.
            // Narrowing the phone's is one-sided on purpose: it removes only what no phone can
            // act on, and changes no desktop behaviour.
            SettingsSection::Scope => {
                if is_phone {
                    "接管方式 局域网 允许局域网 网络 scope"
                } else {
                    "接管方式 tun 局域网 允许局域网 系统代理 网络 权限 scope"
                }
            }
            SettingsSection::EasyTier => {
                "EasyTier 组网 异地 局域网 内网 互联 虚拟网络 mesh 对端 节点 路由 easytier"
            }
            // Only what the card still holds. 环境变量 and 命令行 came in with the clipboard
            // action, which the user asked off the page; leaving the words would surface a card
            // whose one row is a login switch, answering a question the page can no longer answer.
            SettingsSection::Session => "启动与终端 自动启动 开机 启动 登录 登录项 终端 autostart",
            // 备份 is what the user calls it, and 备份位置 is the row the folded form hides —
            // searchable by the name on the row, or the search would hide the fields twice.
            SettingsSection::Sync => {
                "同步 云同步 备份 备份位置 远端 上传 下载 覆盖 webdav s3 bucket 拉取 推送 快照 配置 sync 存储 冲突"
            }
            SettingsSection::Updates => {
                "更新 升级 版本 检查 下载 发布 发行 忽略 有新版本 update 自动检查 github"
            }
            SettingsSection::Script => {
                "配置脚本 内核 sing-box javascript 配置覆写 脚本 quickjs core"
            }
            SettingsSection::About => {
                "关于 诊断 内核状态 内核版本 节点 订阅 规则 dns 复制 about 版本"
            }
        }
    }

    /// Whether this card is on the page for this query, on this platform.
    ///
    /// Availability and matching are one question because they have one answer: a card the
    /// platform cannot fill is not searchable either, and a search that offers a card the page
    /// then refuses to draw is the same bug wearing the search box's clothes.
    pub fn visible(self, keyword: &str) -> bool {
        self.visible_on(
            keyword,
            is_phone(),
            crate::autostart::SUPPORTED,
            EASY_TIER_SUPPORTED,
        )
    }

    /// [`SettingsSection::visible`] with both platform facts passed in, for the same reason
    /// [`SettingsSection::available`] takes one.
    pub fn visible_on(
        self,
        keyword: &str,
        is_phone: bool,
        login_item_supported: bool,
        easy_tier_supported: bool,
    ) -> bool {
        // An empty query matches everything, and matching is lowercased on both sides, so
        // `TUN` and `tun` behave the same. The direction matters: the *query* must appear
        // inside the card's words, so typing a whole sentence finds nothing rather than
        // matching its first word.
        self.available(login_item_supported, easy_tier_supported)
            && (keyword.is_empty() || self.keywords(is_phone).contains(keyword))
    }
}

/// A query in the form every filter on this app compares against.
///
/// Trimmed and lowercased in one place: the settings cards, the process picker and a node
/// search all match by substring, and two of them normalising while one does not is how a
/// trailing space makes a list look empty.
pub fn search_keyword(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Which cards survive the query, in page order.
///
/// Takes the box's raw text and normalises it here, so a caller cannot reach the cards with an
/// untrimmed query: a search box holding only spaces is an empty search, and treating it as a
/// filter would blank the page for someone who typed nothing.
pub fn visible_settings_sections(query: &str) -> Vec<SettingsSection> {
    let keyword = search_keyword(query);
    SettingsSection::ALL
        .into_iter()
        .filter(|section| section.visible(&keyword))
        .collect()
}

/// The name a process is matched by, for the rule editor's picker.
///
/// A path rule wants the path the OS reported; where it reported none, the name is the only
/// thing worth filling in, and an empty field would be a worse answer than a partial one.
pub fn process_rule_value(process: &api::RunningProcess, match_type: CustomRuleMatch) -> String {
    match match_type {
        CustomRuleMatch::ProcessPath => process
            .exe_path
            .clone()
            .filter(|path| !path.trim().is_empty())
            .unwrap_or_else(|| process.name.clone()),
        _ => process.name.clone(),
    }
}

/// Whether a process answers to this query: by name, or by the path it was launched from.
pub fn process_matches(process: &api::RunningProcess, keyword: &str) -> bool {
    if keyword.is_empty() {
        return true;
    }
    process.name.to_lowercase().contains(keyword)
        || process
            .exe_path
            .as_deref()
            .is_some_and(|path| path.to_lowercase().contains(keyword))
}

/// What the remote-sync card says about the last exchange with the remote.
///
/// Three states and not two: an enabled sync that has never run still has work to do, and
/// calling that 已同步 would send the user away believing their other devices were current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
    /// The card is still reading `sync.json`.
    Loading,
    /// Off, so neither button does anything yet.
    Disabled,
    /// On, and nothing has been pushed or pulled from this device yet.
    Pending,
    /// At least one exchange completed, at `updated_at`.
    Synced(u64),
}

impl SyncStatus {
    pub fn label(self) -> &'static str {
        match self {
            SyncStatus::Loading => "读取中",
            SyncStatus::Disabled => "未启用",
            SyncStatus::Pending => "待同步",
            SyncStatus::Synced(_) => "已同步",
        }
    }

    /// The status family the badge wears: a completed sync is the good state, an enabled but
    /// never-run one is the warning that something is outstanding, and off is neither.
    pub fn tint(self) -> Tint {
        match self {
            SyncStatus::Synced(_) => Tint::Success,
            SyncStatus::Pending => Tint::Warning,
            SyncStatus::Loading | SyncStatus::Disabled => Tint::Neutral,
        }
    }

    /// When the last exchange happened, said in local terms rather than as a raw epoch number.
    ///
    /// Days rather than hours because a sync baseline is something a user checks on the order
    /// of weekly, and `4320 小时前` is unreadable at exactly the scale that matters.
    pub fn since_label(self, now: u64, lang: crate::i18n::Lang) -> Option<String> {
        let SyncStatus::Synced(at) = self else {
            return None;
        };
        let ago = now.saturating_sub(at);
        const DAY: u64 = 86_400;
        Some(if ago < 60 {
            crate::i18n::translate(lang, "刚刚")
        } else if ago < DAY {
            crate::i18n::fill_at(lang, "{} 小时前", &[&(ago / 3_600)])
        } else {
            crate::i18n::fill_at(lang, "{} 天前", &[&(ago / DAY)])
        })
    }
}

/// The remote's contents in the words a replacement decision needs.
///
/// A pull overwrites local subscriptions and rules, so the confirm line has to count both sides;
/// a remote that has never been read reports `None` counts and says so rather than claiming zero,
/// which would read as "the remote is empty" right before the user replaced their own work with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncCounts {
    pub remote_subscriptions: usize,
    pub remote_rules: usize,
}

/// The summary under 下载覆盖本机 once it has been armed.
pub fn pull_confirm_summary(
    remote: Option<SyncCounts>,
    local_subscriptions: usize,
    local_rules: usize,
    lang: crate::i18n::Lang,
) -> String {
    match remote {
        Some(counts) => crate::i18n::fill_at(
            lang,
            "将用远端 {} 个订阅 / {} 条规则替换本机 {} 个订阅 / {} 条规则",
            &[
                &counts.remote_subscriptions,
                &counts.remote_rules,
                &local_subscriptions,
                &local_rules,
            ],
        ),
        None => crate::i18n::fill_at(
            lang,
            "将用远端配置替换本机 {} 个订阅 / {} 条规则（远端数量需下载后确认）",
            &[&local_subscriptions, &local_rules],
        ),
    }
}

/// What one sync exchange carried, turned into the sentence the notice reads.
///
/// `dns_count` is `Option` for the same reason the backend's is: an older remote document has no
/// DNS section at all, and the local list survives that case. Saying "0 条专用 DNS" would report
/// an erasure that did not happen.
pub fn sync_result_clause(
    subscription_count: usize,
    rule_count: usize,
    dns_count: Option<usize>,
    lang: crate::i18n::Lang,
) -> String {
    let dns = match dns_count {
        Some(count) => crate::i18n::fill_at(lang, "{} 条专用 DNS", &[&count]),
        None => crate::i18n::translate(lang, "远端未含专用 DNS（保留本机）"),
    };
    crate::i18n::fill_at(
        lang,
        "已同步 {} 个订阅、{} 条分流规则、{}",
        &[&subscription_count, &rule_count, &dns],
    )
}

/// Turn the backend's optimistic-concurrency wording into a sentence with an action in it.
///
/// The remote answers a rejected push with ETag and baseline jargon. The user cannot act on that,
/// and the raw text stays available under 详情 for whoever can, so this maps each known shape of
/// refusal onto the one move that resolves it.
///
/// The `contains` tests stay Chinese on purpose: they read the *backend's* sentence, which this
/// app writes in Chinese whatever the interface says, and translating the query would stop the
/// match. What comes back is the app's own sentence, kept in Chinese — the canonical form every
/// string here is stored in. The conflict panel stays up until the user resolves it, and long
/// enough to switch language over, so the lookup happens where it is drawn.
pub fn classify_sync_error(raw: &str) -> (String, bool) {
    if raw.contains("已被其他设备修改") || raw.contains("已被其它设备修改") {
        (
            "远端配置已被其它设备更新，请先下载覆盖本机或明确覆盖远端".to_owned(),
            true,
        )
    } else if raw.contains("ETag") || raw.contains("etag") {
        (
            "远端存储不支持安全上传，请改用「覆盖远端」".to_owned(),
            true,
        )
    } else if raw.contains("基线") {
        (
            "本机尚无该远端目标的同步基线，请先下载覆盖本机或覆盖远端".to_owned(),
            true,
        )
    } else if raw.contains("revision") || raw.contains("Revision") {
        (
            "远端版本校验未通过，请下载覆盖本机或覆盖远端".to_owned(),
            true,
        )
    } else {
        (raw.to_owned(), false)
    }
}

/// Which fields a provider's form holds.
///
/// Two providers, two disjoint address sets, on purpose: `webdav_endpoint` and `s3_endpoint` are
/// separate stored fields precisely so switching the segment can never save an address typed for
/// the other one. The enum is that decision made visible in the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncProviderForm {
    WebDav,
    S3,
}

impl SyncProviderForm {
    pub fn from_kind(kind: api::SyncProviderKind) -> Self {
        match kind {
            api::SyncProviderKind::WebDav => SyncProviderForm::WebDav,
            api::SyncProviderKind::S3 => SyncProviderForm::S3,
        }
    }

    /// The segment's label. Both are proper nouns of the storage being spoken to, so they stay
    /// untranslated on a Chinese page.
    pub fn label(self) -> &'static str {
        match self {
            SyncProviderForm::WebDav => "WebDAV",
            SyncProviderForm::S3 => "S3 兼容",
        }
    }

    /// Whether the address field names a public service or a self-hosted one, which is the one
    /// thing the placeholder has to say.
    pub fn endpoint_label(self) -> &'static str {
        match self {
            SyncProviderForm::WebDav => "WebDAV 地址",
            SyncProviderForm::S3 => "S3 Endpoint",
        }
    }

    pub fn endpoint_placeholder(self) -> &'static str {
        match self {
            SyncProviderForm::WebDav => "https://dav.example.com/dav/files/user",
            // S3's empty endpoint is a meaningful value: it selects AWS. The placeholder has to
            // say that, or a user leaves it blank believing nothing was chosen.
            SyncProviderForm::S3 => "留空使用 AWS，或填写 https://s3.example.com",
        }
    }

    /// The credential fields, in the order a user fills them.
    ///
    /// Each names the stored field it edits, which is what lets one setter own all nine: the form
    /// iterates this list rather than keeping its own copy of which label writes where, and those
    /// two copies drifting is how a typed password ends up saved into the username.
    pub fn fields(self) -> Vec<SyncFieldSpec> {
        match self {
            SyncProviderForm::WebDav => vec![
                SyncFieldSpec::new(SyncField::Username, "用户名", "", false),
                SyncFieldSpec::new(
                    SyncField::Password,
                    "密码 / 应用密码",
                    "网盘的应用密码比主密码更安全",
                    true,
                ),
            ],
            SyncProviderForm::S3 => vec![
                SyncFieldSpec::new(SyncField::Bucket, "Bucket", "", false),
                SyncFieldSpec::new(SyncField::Region, "Region", "us-east-1", false),
                SyncFieldSpec::new(SyncField::AccessKey, "Access Key", "", false),
                SyncFieldSpec::new(SyncField::SecretKey, "Secret Key", "", true),
            ],
        }
    }
}

/// One field of the sync form: which stored value it edits, what it is called, and whether it is
/// a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFieldSpec {
    pub field: SyncField,
    pub label: &'static str,
    pub placeholder: &'static str,
    pub secret: bool,
}

impl SyncFieldSpec {
    fn new(field: SyncField, label: &'static str, placeholder: &'static str, secret: bool) -> Self {
        Self {
            field,
            label,
            placeholder,
            secret,
        }
    }
}

/// Which stored field a sync form input edits.
///
/// An enum rather than nine closures because the form and the store then agree on one list of
/// names: the page cannot write a field the config does not have, and adding a provider field is
/// one variant plus one row in `SyncProviderForm::fields`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncField {
    WebDavEndpoint,
    S3Endpoint,
    Path,
    Username,
    Password,
    Bucket,
    Region,
    AccessKey,
    SecretKey,
}

impl SyncField {
    pub fn read(self, config: &api::SyncConfig) -> &str {
        match self {
            SyncField::WebDavEndpoint => &config.webdav_endpoint,
            SyncField::S3Endpoint => &config.s3_endpoint,
            SyncField::Path => &config.path,
            SyncField::Username => &config.username,
            SyncField::Password => &config.password,
            SyncField::Bucket => &config.bucket,
            SyncField::Region => &config.region,
            SyncField::AccessKey => &config.access_key,
            SyncField::SecretKey => &config.secret_key,
        }
    }

    pub fn write(self, config: &mut api::SyncConfig, value: &str) {
        let slot = match self {
            SyncField::WebDavEndpoint => &mut config.webdav_endpoint,
            SyncField::S3Endpoint => &mut config.s3_endpoint,
            SyncField::Path => &mut config.path,
            SyncField::Username => &mut config.username,
            SyncField::Password => &mut config.password,
            SyncField::Bucket => &mut config.bucket,
            SyncField::Region => &mut config.region,
            SyncField::AccessKey => &mut config.access_key,
            SyncField::SecretKey => &mut config.secret_key,
        };
        *slot = value.to_owned();
    }
}

/// Whether a sync target is complete enough to try.
///
/// Checked here rather than left to the remote, because an address with no path writes to the
/// storage root and a path with no address cannot be dialed at all — both fail after a request
/// the user paid for, and both are visible before one is sent.
pub fn sync_target_incomplete(
    form: SyncProviderForm,
    config: &api::SyncConfig,
) -> Option<&'static str> {
    if config.path.trim().is_empty() {
        return Some("远程路径");
    }
    let address = match form {
        SyncProviderForm::WebDav => &config.webdav_endpoint,
        // S3's blank endpoint is AWS, which is a complete answer rather than a missing one.
        SyncProviderForm::S3 => {
            if config.bucket.trim().is_empty() {
                return Some("Bucket");
            }
            if config.access_key.trim().is_empty() || config.secret_key.trim().is_empty() {
                return Some("Access Key / Secret Key");
            }
            return None;
        }
    };
    if address.trim().is_empty() {
        return Some(form.endpoint_label());
    }
    if config.username.trim().is_empty() || config.password.trim().is_empty() {
        return Some("用户名 / 密码");
    }
    None
}

/// What the folded sync form holds, in one line: where it writes, and what is still missing.
///
/// The form is six or eight fields, which is a wall on a card that also carries a badge, a
/// switch, a note and four actions — the user asked for it folded because the whole set showed at
/// once. A fold is only honest if the closed state still answers "what is in there", and this is
/// that answer. It says nothing secret: an address and a path name a server, and the password is
/// not part of it, exactly as the card's badge never quotes the token.
///
/// An unfilled target says 尚未填写 rather than showing a bare provider name, because "S3 兼容" over
/// an empty form reads as a chosen provider and hides that there is nothing to dial. A half-filled
/// one names the missing field, which is the same words `sync_target_incomplete` uses to park the
/// remote buttons — so the line under the caret and the parked buttons can never disagree.
pub fn sync_target_summary(
    form: SyncProviderForm,
    config: &api::SyncConfig,
    lang: crate::i18n::Lang,
) -> String {
    if sync_target_untouched(form, config) {
        return crate::i18n::translate(lang, "尚未填写");
    }
    let address = match form {
        SyncProviderForm::WebDav => &config.webdav_endpoint,
        SyncProviderForm::S3 => &config.s3_endpoint,
    };
    let address = address.trim();
    let path = config.path.trim();
    // `form.label()` is a key (S3 兼容 / WebDAV), and the missing-field word is ours.
    let mut line = crate::i18n::translate(lang, form.label());
    // S3's blank endpoint is AWS — a chosen destination rather than a gap, so it gets named. A
    // blank WebDAV address is a gap, and the gap is what the missing-field note says.
    match (form, address.is_empty()) {
        (SyncProviderForm::S3, true) => line.push_str(" · AWS"),
        (_, true) => {}
        (_, false) => {
            line.push_str(" · ");
            line.push_str(sync_address_host(address));
        }
    }
    if !path.is_empty() {
        line.push_str(&format!(" /{path}"));
    }
    if let Some(missing) = sync_target_incomplete(form, config) {
        line.push_str(&crate::i18n::in_parens_at(
            lang,
            &crate::i18n::fill_at(lang, "缺 {}", &[&missing]),
        ));
    }
    line
}

/// Whether the form holds nothing but the defaults the app wrote itself.
///
/// The path is not part of this test: `SyncConfig::default()` names `kitty-pro-sync.json`, so a
/// path alone proves nothing about whether a user was here. An address or a credential does.
/// Without this, a brand-new profile's closed fold would read
/// "WebDAV · /kitty-pro-sync.json（缺 WebDAV 地址）" — a sentence about a target that was never
/// chosen, where the honest line is that nothing has been filled in.
pub fn sync_target_untouched(form: SyncProviderForm, config: &api::SyncConfig) -> bool {
    let address = match form {
        SyncProviderForm::WebDav => &config.webdav_endpoint,
        SyncProviderForm::S3 => &config.s3_endpoint,
    };
    if !address.trim().is_empty() {
        return false;
    }
    match form {
        SyncProviderForm::WebDav => {
            config.username.trim().is_empty() && config.password.trim().is_empty()
        }
        // S3 on AWS needs a bucket and keys, so those are what say someone got here.
        SyncProviderForm::S3 => {
            config.bucket.trim().is_empty()
                && config.access_key.trim().is_empty()
                && config.secret_key.trim().is_empty()
        }
    }
}

/// The host of a stored address: the part that says *which* server, without the scheme and the
/// directories that make a summary line wrap.
///
/// Deliberately not a URL parse. These fields take whatever the user pasted — a bare host, a path
/// with a trailing slash, a share link — and a parser that rejected them would blank the summary
/// for exactly the configurations a user most wants to check at a glance.
pub fn sync_address_host(address: &str) -> &str {
    let without_scheme = match address.split_once("://") {
        Some((_, rest)) => rest,
        None => address,
    };
    let host = without_scheme.split('/').next().unwrap_or(without_scheme);
    if host.is_empty() {
        address
    } else {
        host
    }
}

/// What the update card's badge says.
///
/// `checking` and `loaded` come before the state because both describe the card's own knowledge,
/// which is what the user is asking about when the badge is the only thing on screen: 已是最新
/// printed over a card that has not read anything yet is a claim the app cannot support.
pub fn update_badge_label(
    state: api::update::AppUpdateState,
    checking: bool,
    loaded: bool,
    snoozed: bool,
) -> &'static str {
    use api::update::AppUpdateState as S;
    if checking {
        "检查中"
    } else if !loaded {
        "读取中"
    } else if snoozed {
        // Otherwise the header would read 有更新 over a card that says 已忽略.
        "已忽略"
    } else {
        match state {
            S::Available => "有更新",
            S::UpToDate => "已是最新",
            S::Unsupported => "不支持",
            S::Failed => "检查失败",
            S::Idle => "尚未检查",
        }
    }
}

/// The status to show: the backend's answer if there is one, else a failure if the last attempt
/// failed, else "not asked yet".
///
/// The three are genuinely different and the card renders them differently, which is why the
/// store keeps the error apart from the status rather than storing one `AppUpdateState::Failed`.
pub fn update_display_state(
    answer: Option<&api::update::AppUpdateStatus>,
    failure: Option<&str>,
) -> api::update::AppUpdateState {
    match answer {
        Some(answer) => answer.state,
        None if failure.is_some() => api::update::AppUpdateState::Failed,
        None => api::update::AppUpdateState::Idle,
    }
}

/// Elapsed time in the largest unit that still reads as "recent".
///
/// `lang` is a parameter rather than a read of the current language so this stays a pure function:
/// `domain` is unit-tested without a reactive runtime, and `i18n::translate` is the half of that
/// module that does not need one.
pub fn relative_age(seconds_ago: u64, lang: crate::i18n::Lang) -> String {
    use crate::i18n::{self, translate};
    if seconds_ago == 0 {
        return translate(lang, "刚刚");
    }
    const MINUTE: u64 = 60;
    const HOUR: u64 = MINUTE * 60;
    const DAY: u64 = HOUR * 24;
    if seconds_ago < MINUTE {
        i18n::fill_at(lang, "{} 秒前", &[&seconds_ago])
    } else if seconds_ago < HOUR {
        i18n::fill_at(lang, "{} 分钟前", &[&(seconds_ago / MINUTE)])
    } else if seconds_ago < DAY {
        i18n::fill_at(lang, "{} 小时前", &[&(seconds_ago / HOUR)])
    } else {
        i18n::fill_at(lang, "{} 天前", &[&(seconds_ago / DAY)])
    }
}

/// Age of an event stamped `then`, measured against `now`.
///
/// `None` while the answering clock is unknown. Both numbers come from the backend: the machine
/// that contacted the release feed is the only one whose clock means anything for a timestamp it
/// wrote, and a client with no usable clock would otherwise render "从未检查" forever. Zero for
/// `then` is "never", not the epoch.
pub fn age_label(then: u64, now: u64, lang: crate::i18n::Lang) -> Option<String> {
    if now == 0 {
        return None;
    }
    Some(if then == 0 {
        crate::i18n::translate(lang, "从未检查")
    } else {
        relative_age(now.saturating_sub(then), lang)
    })
}

/// The auto-check row's subtitle: how often it runs, and when it last did.
pub fn auto_check_label(
    auto_check: bool,
    last_check_at: u64,
    server_time: u64,
    lang: crate::i18n::Lang,
) -> String {
    if !auto_check {
        return crate::i18n::translate(lang, "仅手动检查，启动时不再联网");
    }
    match age_label(last_check_at, server_time, lang) {
        Some(age) => crate::i18n::fill_at(lang, "每天一次 · {}", &[&age]),
        None => crate::i18n::translate(lang, "每天一次 · 启动时检查"),
    }
}

/// The release line: the title, then the version and age — unless the title already *is* the
/// version.
///
/// A release can be named anything and this project names them exactly like their tags, so
/// printing both lines reads "v1.0.9 / v1.0.9 · 13 天前". The version earns its own place only
/// when it adds something.
pub fn release_subtitle(title: &str, version: &str, age: String) -> String {
    let trimmed = title.trim().trim_start_matches(['v', 'V']);
    if trimmed.eq_ignore_ascii_case(version.trim()) {
        age
    } else {
        format!("v{version} · {age}")
    }
}

/// Whether a status is an update the user has not already declined.
pub fn update_is_actionable(answer: Option<&api::update::AppUpdateStatus>) -> bool {
    answer.is_some_and(|answer| {
        answer.state == api::update::AppUpdateState::Available && !answer.snoozed
    })
}

/// Whether a check should be announced, and the version to name in the notice.
///
/// A launch check stays quiet unless there is something to act on — the card reading 已是最新 is
/// enough, and a notice for it would be noise on every start. And one release is announced once:
/// the daily re-check finds the same release every time it runs, so without this the same notice
/// would arrive again on the next launch of the same week.
pub fn update_announcement(
    announced: Option<&str>,
    answer: Option<&api::update::AppUpdateStatus>,
) -> Option<String> {
    if !update_is_actionable(answer) {
        return None;
    }
    let version = answer?.latest.as_ref()?.version.clone();
    (announced != Some(version.as_str())).then_some(version)
}

/// What a page's floating action looks like, given whether its work is live.
///
/// The original app draws its power button twice: an inset surface with a short shadow while
/// nothing runs, the accent fill with a glow and a halo once it does. That is worth copying for
/// a reason beyond taste — a disc that is orange either way spends the one colour in the app
/// that could answer "is it running?", and answers nothing.
///
/// The rule lives here rather than in the view so both halves can be tested: a real lit state
/// needs a running core, which no headless test starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscSkin {
    /// Neutral fill, one short shadow to sit the disc on the page.
    Idle,
    /// Accent fill, its glow, and the 6pt halo that reads as "lit".
    Live,
}

impl DiscSkin {
    /// The page's state decides the skin: 总览 asks whether the core is up, 节点 whether a
    /// sweep is in flight, 日志 whether the feed is flowing.
    pub fn for_state(live: bool) -> Self {
        if live {
            DiscSkin::Live
        } else {
            DiscSkin::Idle
        }
    }

    /// The theme role the fill comes from. Kept a role name so no color literal appears here.
    pub fn fill_role(self) -> &'static str {
        match self {
            DiscSkin::Live => "primary",
            DiscSkin::Idle => "muted",
        }
    }

    /// The role the glyph takes, chosen so both states clear AA against their own fill.
    pub fn glyph_role(self) -> &'static str {
        match self {
            DiscSkin::Live => "primary-foreground",
            DiscSkin::Idle => "text-soft",
        }
    }

    /// How many shadow layers the disc carries: the lit one has the glow and the halo, the idle
    /// one only its own lift.
    pub fn shadow_layers(self) -> usize {
        match self {
            DiscSkin::Live => 2,
            DiscSkin::Idle => 1,
        }
    }
}

#[cfg(test)]
mod disc_skin_tests {
    use super::DiscSkin;

    /// The whole point of the two skins is that they differ, in fill and in weight both.
    #[test]
    fn a_live_disc_is_painted_differently_from_an_idle_one() {
        assert_ne!(DiscSkin::Idle.fill_role(), DiscSkin::Live.fill_role());
        assert_ne!(DiscSkin::Idle.glyph_role(), DiscSkin::Live.glyph_role());
        assert_eq!(DiscSkin::Idle.shadow_layers(), 1);
        assert_eq!(DiscSkin::Live.shadow_layers(), 2);
    }

    #[test]
    fn the_state_maps_to_the_skin_in_one_direction_only() {
        assert_eq!(DiscSkin::for_state(false), DiscSkin::Idle);
        assert_eq!(DiscSkin::for_state(true), DiscSkin::Live);
    }

    /// The accent carries the live state and nothing else does: an idle disc must not be able
    /// to claim a running core by borrowing its colour.
    #[test]
    fn only_the_live_skin_wears_the_accent() {
        assert_eq!(DiscSkin::Live.fill_role(), "primary");
        assert_ne!(DiscSkin::Idle.fill_role(), "primary");
    }
}

/// The size of a switch, and the distance its thumb travels.
///
/// The deleted Dioxus `packages/ui` stated these once (`.switch` / `.switch::after` in
/// `app.css`) and every toggle reused them; the NSH control has no look of its own, so the same
/// numbers are read
/// from here instead of being repeated at each of the ten call sites — where a changed `inset`
/// would silently stop matching `travel`, which is exactly the bug this struct exists to
/// prevent. It was a real one: the thumb never moved, so every switch on screen looked on and
/// off at once.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwitchGeometry {
    /// The switch's own height: the track plus a point of press area.
    pub box_height: f32,
    /// The switch's width. The track fills it, so this is the layout the rows reserve.
    pub box_width: f32,
    pub track_height: f32,
    pub track_width: f32,
    pub track_radius: f32,
    /// The gap between the track's border and the thumb, on either side.
    pub inset: f32,
    /// The thumb's side. It is a square, and round.
    pub thumb: f32,
}

impl Default for SwitchGeometry {
    fn default() -> Self {
        Self {
            box_height: 23.0,
            box_width: 40.0,
            track_height: 23.0,
            track_width: 40.0,
            track_radius: 12.0,
            inset: 3.0,
            thumb: 16.0,
        }
    }
}

impl SwitchGeometry {
    /// How far the thumb slides when the switch is turned on: the track's inside width, minus
    /// the thumb, minus both insets. Derived rather than written down, because the number that
    /// looks right is the one that leaves the thumb exactly `inset` from the far end — 16pt on
    /// the original's 40×23 track with a 16pt thumb and a 1pt border.
    pub fn travel(self) -> f32 {
        let inside = (self.track_width - 2.0).max(0.0);
        (inside - self.thumb - 2.0 * self.inset).max(0.0)
    }

    /// Whether the thumb still sits inside the track in both states: the slide plus the thumb
    /// plus the far inset must not exceed the track's inside width, and the thumb must be
    /// shorter than the track's inside height, which is where `items_center` puts it. A track
    /// whose numbers are edited into an impossible shape is a layout bug worth failing a test
    /// over, since it draws as a thumb clipped at the end of the track.
    pub fn thumb_fits(self) -> bool {
        self.travel() + self.thumb + self.inset <= (self.track_width - 2.0).max(0.0)
            && self.thumb <= (self.track_height - 2.0).max(0.0)
    }
}

#[cfg(test)]
mod switch_geometry_tests {
    use super::SwitchGeometry;

    #[test]
    fn the_default_switch_matches_the_originals_measurements() {
        // `.switch` is 40x23 with a 12px radius; `.switch::after` is 16px, 3px from the
        // border, and moves 16px. These are the values `app.css` carries, so a change here
        // is a deliberate redesign rather than a slip.
        let geo = SwitchGeometry::default();
        assert_eq!((geo.track_width, geo.track_height), (40.0, 23.0));
        assert_eq!((geo.thumb, geo.inset, geo.track_radius), (16.0, 3.0, 12.0));
        assert_eq!(geo.travel(), 16.0);
    }

    #[test]
    fn travel_is_the_room_left_between_the_two_insets() {
        // A wider track buys the thumb a longer slide, point for point.
        let wide = SwitchGeometry {
            track_width: 52.0,
            ..SwitchGeometry::default()
        };
        assert_eq!(wide.travel(), 28.0);
        // A bigger thumb takes the same room back.
        let big = SwitchGeometry {
            track_width: 52.0,
            thumb: 20.0,
            ..SwitchGeometry::default()
        };
        assert_eq!(big.travel(), 24.0);
        // The thumb starts `inset` from the near end, so the checked far edge sits `inset`
        // from the far end — the same gap on both sides, which is what makes it look centred.
        assert_eq!(
            big.inset + big.travel() + big.thumb,
            big.track_width - 2.0 - big.inset
        );
    }

    #[test]
    fn a_track_too_small_for_its_thumb_never_yields_a_negative_slide() {
        let geo = SwitchGeometry {
            track_width: 20.0,
            thumb: 24.0,
            ..SwitchGeometry::default()
        };
        assert_eq!(geo.travel(), 0.0);
        assert!(!geo.thumb_fits());
    }

    #[test]
    fn every_state_pair_of_the_default_geometry_is_drawable() {
        assert!(SwitchGeometry::default().thumb_fits());
    }
}

#[cfg(test)]
mod group_tests {

    use super::*;

    fn node(tag: &str, name: &str) -> ProxyNode {
        ProxyNode {
            tag: tag.to_owned(),
            name: name.to_owned(),
            protocol: ProxyProtocol::Vless,
            server: "edge.example.test".to_owned(),
            port: 443,
            auth: proxy_core::ProxyAuth::Uuid {
                uuid: "11111111-1111-1111-1111-111111111111".to_owned(),
                alter_id: None,
                flow: None,
            },
            transport: proxy_core::TransportOptions::default(),
            tls: proxy_core::TlsOptions::default(),
            hysteria2: None,
        }
    }

    fn group(tag: &str, kind: ProxyGroupKind, outbounds: &[&str], selected: &str) -> ProxyGroup {
        ProxyGroup {
            tag: tag.to_owned(),
            kind,
            outbounds: outbounds.iter().map(|tag| (*tag).to_owned()).collect(),
            selected: selected.to_owned(),
        }
    }

    fn latency(tag: &str, latency_ms: Option<u64>) -> api::NodeLatency {
        api::NodeLatency {
            tag: tag.to_owned(),
            latency_ms,
            error: latency_ms
                .map(|_| None)
                .unwrap_or(Some("timeout".to_owned())),
        }
    }

    /// The bug this closes: `selected_tag` is what the list shows and what the config's
    /// `default` is built from, but `apply_proxy_group_selections` then overwrites that default
    /// with `group_selections["proxy"]`. A pick that moved only the first left the core dialing
    /// the node the user had just replaced.
    #[test]
    fn a_pick_moves_the_remembered_proxy_group_choice_with_it() {
        let mut selections = HashMap::new();
        sync_proxy_group_selection(&mut selections, "subscription-1-a");
        assert_eq!(
            selections.get("proxy").map(String::as_str),
            Some("subscription-1-a")
        );

        sync_proxy_group_selection(&mut selections, "subscription-1-b");
        assert_eq!(
            selections.get("proxy").map(String::as_str),
            Some("subscription-1-b"),
            "a second pick left the first choice remembered, which the engine applies last"
        );
    }

    /// With nothing selected there is no choice to remember, and leaving an empty string would
    /// make `apply_proxy_group_selections` hunt for a member named "" (it rejects it, but the
    /// entry would survive a save and reappear in the profile forever).
    #[test]
    fn clearing_the_selection_clears_the_group_entry() {
        let mut selections = HashMap::from([("proxy".to_owned(), "a".to_owned())]);
        sync_proxy_group_selection(&mut selections, "");
        assert!(!selections.contains_key("proxy"));
    }

    /// The `proxy` entry is derived from `selected_tag`, so a hand-written map must not be able
    /// to keep a choice the node list no longer offers while the list shows something else.
    #[test]
    fn other_groups_keep_their_own_choice() {
        let mut selections = HashMap::from([
            ("proxy".to_owned(), "a".to_owned()),
            ("auto".to_owned(), "b".to_owned()),
        ]);
        sync_proxy_group_selection(&mut selections, "c");
        assert_eq!(selections.get("proxy").map(String::as_str), Some("c"));
        assert_eq!(selections.get("auto").map(String::as_str), Some("b"));
    }

    #[test]
    fn a_remembered_choice_only_counts_while_it_names_a_member() {
        let group = group("proxy", ProxyGroupKind::Selector, &["a", "b"], "a");
        let live = HashMap::from([("proxy".to_owned(), "b".to_owned())]);
        assert_eq!(group_selected(&group, &live), "b");

        // A choice from before a refresh, naming a node that is gone: the config's own default
        // is the honest answer, and it is also what the core is actually using.
        let stale = HashMap::from([("proxy".to_owned(), "gone".to_owned())]);
        assert_eq!(group_selected(&group, &stale), "a");
        assert_eq!(group_selected(&group, &HashMap::new()), "a");
    }

    #[test]
    fn members_keep_their_kind_and_resolve_to_nodes() {
        let nodes = vec![node("a", "东京 01"), node("b", "大阪 02")];
        let groups = vec![
            group(
                "proxy",
                ProxyGroupKind::Selector,
                &["a", "b", "direct"],
                "a",
            ),
            group("fast", ProxyGroupKind::UrlTest, &["a"], "a"),
        ];
        let members = visible_proxy_groups(&groups, &nodes, &HashMap::new(), &HashMap::new(), "")
            .into_iter()
            .find(|(group, _, _)| group.tag == "proxy")
            .expect("the proxy group is listed")
            .1;
        assert_eq!(members.len(), 3);
        assert_eq!(
            members[0].node.as_ref().map(|node| node.name.as_str()),
            Some("东京 01")
        );
        // A nested group is a member without a node: it has a kind, and no address to show.
        assert_eq!(members[2].tag, "direct");
        assert_eq!(members[2].node, None);
        assert_eq!(members[2].nested_kind, None);
        assert_eq!(
            members
                .iter()
                .find(|member| member.tag == "fast")
                .map(|member| member.nested_kind),
            None,
            "`fast` is not a member of `proxy`, so it is not listed as one"
        );
        // The urltest group lists only its own member, and the search text finds a node by the
        // name its provider gave it rather than by the namespaced tag.
        let named = visible_proxy_groups(&groups, &nodes, &HashMap::new(), &HashMap::new(), "大阪")
            .into_iter()
            .find(|(group, _, _)| group.tag == "proxy")
            .expect("a match keeps the group");
        assert_eq!(named.1.len(), 1);
        assert_eq!(named.1[0].tag, "b");
    }

    #[test]
    fn a_group_whose_members_are_all_filtered_out_is_not_listed() {
        let nodes = vec![node("a", "东京 01")];
        let groups = vec![group("proxy", ProxyGroupKind::Selector, &["a"], "a")];
        assert!(
            visible_proxy_groups(&groups, &nodes, &HashMap::new(), &HashMap::new(), "nope")
                .is_empty()
        );
    }

    #[test]
    fn measured_nodes_outrank_unmeasured_and_failures() {
        let nodes = vec![
            node("a", "a"),
            node("b", "b"),
            node("c", "c"),
            node("d", "d"),
        ];
        let group = group(
            "proxy",
            ProxyGroupKind::Selector,
            &["a", "b", "c", "d"],
            "a",
        );
        let latency = HashMap::from([
            ("a".to_owned(), latency("a", Some(300))),
            ("b".to_owned(), latency("b", Some(40))),
            ("c".to_owned(), latency("c", None)),
        ]);
        let groups = [group.clone()];
        let mut members = group_members(&group, &groups, &nodes, "");
        sort_group_members(&mut members, &latency);
        assert_eq!(
            members.iter().map(|m| m.tag.as_str()).collect::<Vec<_>>(),
            vec!["b", "a", "d", "c"],
            "fastest first, then unmeasured, then the one that failed"
        );
    }

    #[test]
    fn an_automatic_group_is_not_offered_as_a_choice() {
        assert!(group_is_selectable(ProxyGroupKind::Selector));
        assert!(!group_is_selectable(ProxyGroupKind::UrlTest));
    }

    #[test]
    fn engine_outbounds_are_named_not_dumped() {
        let nodes = vec![node("a", "东京 01")];
        assert_eq!(outbound_display_name("a", &nodes), "东京 01");
        assert_eq!(outbound_display_name("direct", &nodes), "直连");
        assert_eq!(outbound_display_name("block", &nodes), "拦截");
        // A nested group has no friendlier name than its tag, which is what the provider chose.
        assert_eq!(outbound_display_name("HK", &nodes), "HK");
    }

    /// The coupling `sync_proxy_group_selection` exists for, shown against the engine rather
    /// than asserted about it. `api`'s config builder runs two steps in this order: it asks
    /// `build_singbox_config` for a config, whose `proxy` selector defaults to `selected_tag`,
    /// and then runs `apply_proxy_group_selections`, which overwrites that default with
    /// `group_selections["proxy"]`. A pick that moved only the first produced a config pointing
    /// back at the node it had just replaced — and the second step wins, so the stale field is
    /// the one the core obeys. If that order ever changes, the first assertion fails and says so.
    #[test]
    fn a_stale_group_choice_overrides_the_selection_the_engine_builds() {
        let nodes = vec![node("a", "东京 01"), node("b", "大阪 02")];
        let request = proxy_core::ConnectionRequest {
            nodes: nodes.clone(),
            selected_tag: "b".to_owned(),
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };
        let options = proxy_core::SingBoxOptions::default();
        let proxy_default = |selections: HashMap<String, String>| {
            let mut request = request.clone();
            request.group_selections = selections;
            let mut config = proxy_core::build_singbox_config(&request, &options);
            proxy_core::apply_proxy_group_selections(&mut config, &request.group_selections);
            proxy_core::extract_proxy_groups(&config)
                .into_iter()
                .find(|group| group.tag == "proxy")
                .expect("a node list always yields the built-in proxy group")
                .selected
        };

        // Both fields on the new node, which is what the app writes: the answer is the choice.
        let mut agreed = HashMap::new();
        sync_proxy_group_selection(&mut agreed, "b");
        assert_eq!(proxy_default(agreed), "b");

        // Only `selected_tag` moved, the shape a pick left behind before this was fixed. The
        // remembered entry wins, so the core would dial the node the user had just replaced.
        assert_eq!(
            proxy_default(HashMap::from([("proxy".to_owned(), "a".to_owned())])),
            "a",
            "the engine stopped letting the remembered group choice override the selection, so \
             `sync_proxy_group_selection` is no longer needed and this test should say so"
        );
    }

    /// The wording is what a Chinese-reading user sees, and the internal `selector`/`urltest`
    /// must never appear: the original calls this out as F17.
    #[test]
    fn group_kinds_are_labelled_without_engine_jargon() {
        assert_eq!(proxy_group_kind_label(ProxyGroupKind::Selector), "手动选择");
        assert_eq!(proxy_group_kind_label(ProxyGroupKind::UrlTest), "自动测速");
    }

    /// The search matches the protocol word as well as the name, which is how "ss" finds a
    /// Shadowsocks node whose display name says nothing about it.
    #[test]
    fn the_search_reads_the_protocol_as_well_as_the_name() {
        let mut ss = node("subscription-1-ss", "隐藏节点");
        ss.protocol = ProxyProtocol::Shadowsocks;
        let groups = vec![group(
            "proxy",
            ProxyGroupKind::Selector,
            &["subscription-1-ss"],
            "subscription-1-ss",
        )];
        let hits = visible_proxy_groups(&groups, &[ss], &HashMap::new(), &HashMap::new(), "shadow");
        assert_eq!(hits.len(), 1, "searching the protocol must find the node");
    }
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;

    fn facts() -> DiagnosticFacts {
        DiagnosticFacts {
            app_version: "0.1.0".to_owned(),
            platform: "Desktop".to_owned(),
            core_state: "running".to_owned(),
            core_version: Some("1.13.14".to_owned()),
            tunnel_mode: TunnelMode::Rule,
            tun_enabled: true,
            allow_lan: false,
            node_count: 12,
            subscription_count: 2,
            rule_count: 3,
            dns_count: 1,
        }
    }

    #[test]
    fn the_report_names_every_state_it_can_be_asked_about() {
        let report = diagnostic_report(&facts());
        assert_eq!(
            report,
            "Kitty Pro 诊断信息\n\
             界面平台: Desktop\n\
             内核状态: 内核运行中 (running)\n\
             内核版本: 1.13.14\n\
             分流模式: 规则模式\n\
             TUN: 开启 · 局域网: 关闭 (本地代理 7890)\n\
             节点: 12 · 订阅: 2\n\
             自定义规则: 3 · 专用 DNS: 1"
        );
    }

    /// An unknown version is the common case before the core has answered, and the one place
    /// the report must not print `None`.
    #[test]
    fn an_unread_core_version_is_said_rather_than_left_blank() {
        let mut quiet = facts();
        quiet.core_version = None;
        quiet.core_state = "unavailable".to_owned();
        let report = diagnostic_report(&quiet);
        assert!(report.contains("内核版本: 未检测到版本"), "{report}");
        assert!(report.contains("内核不可用 (unavailable)"), "{report}");
        assert!(
            !report.contains("None"),
            "the report is pasted into a bug report; a Rust `None` there is a lie about the \
             app's own words"
        );
    }

    #[test]
    fn the_build_line_falls_back_when_the_core_is_not_ready() {
        assert_eq!(
            about_build_label("0.1.0", Some("1.13.14"), "Desktop", ZH),
            "v0.1.0 · sing-box 1.13.14 · Desktop"
        );
        assert_eq!(
            about_build_label("0.1.0", None, "Mobile", ZH),
            "v0.1.0 · sing-box 未就绪 · Mobile"
        );
    }

    /// The label this app prints is the only thing `proxy_core::update` has to decide
    /// which asset a user is offered, and the two crates spell the channels
    /// independently — nothing else would notice one of them renaming. The web arm is
    /// the one that was already wrong: NSH's `is_desktop()` is true of a browser on a
    /// desktop idiom, so a page reported "Desktop" and a self-hosted server was offered
    /// the desktop `.zip`.
    #[test]
    fn every_channel_label_names_a_release_kind() {
        use proxy_core::ReleaseKind;
        let channels = [
            (update_channel_label(true, true), ReleaseKind::WebServer),
            (update_channel_label(true, false), ReleaseKind::WebServer),
            (update_channel_label(false, true), ReleaseKind::Desktop),
            (update_channel_label(false, false), ReleaseKind::Android),
        ];
        for (label, kind) in channels {
            assert_eq!(
                ReleaseKind::from_platform(label),
                Some(kind),
                "`{label}` is a label this crate prints"
            );
        }
        // A browser on a desktop idiom is the pair that used to fall through to the
        // desktop arm, so it is asserted once more on its own: `is_web` has to win.
        assert_eq!(
            update_channel_label(true, true),
            "Web Control",
            "a page must never be classified by its viewport"
        );
    }

    /// LAN sharing changes both the switch's words and the port the report names, so the two
    /// cannot drift apart and blame the wrong listener.
    #[test]
    fn the_report_names_the_endpoint_the_switch_implies() {
        let mut lan = facts();
        lan.allow_lan = true;
        assert!(diagnostic_report(&lan).contains("局域网: 开启 (局域网代理 7890)"));
        assert!(diagnostic_report(&facts()).contains("局域网: 关闭 (本地代理 7890)"));
    }

    #[test]
    fn a_card_answers_to_its_own_words_and_to_english() {
        assert!(SettingsSection::Scope.visible("tun"));
        assert!(SettingsSection::Scope.visible("TUN".to_lowercase().as_str()));
        assert!(SettingsSection::About.visible("诊断"));
        assert!(SettingsSection::About.visible("dns"));
        assert!(!SettingsSection::About.visible("tun"));
        assert!(!SettingsSection::Appearance.visible("诊断"));
    }

    /// An empty query is not a filter: it has to leave the page as it was.
    ///
    /// Counted against `ALL` rather than a literal, so the list the search reads is the list the
    /// page draws — a card added to one and not the other is a card that either cannot be found
    /// or cannot be shown.
    #[test]
    fn an_empty_query_keeps_the_whole_page() {
        // Compared against the cards this platform can actually show, not against `ALL`:
        // a phone draws no 启动与终端, so the literal would make this test disagree with the
        // page it exists to guard. The invariant is unchanged — the search's list is the
        // page's list — it is just no longer pinned to a number that moves with the platform.
        let available = SettingsSection::ALL
            .iter()
            .filter(|section| section.available(crate::autostart::SUPPORTED, EASY_TIER_SUPPORTED))
            .count();
        assert_eq!(
            visible_settings_sections("").len(),
            available,
            "an empty query does not show every card this platform has"
        );
        assert_eq!(
            visible_settings_sections("   ").len(),
            available,
            "a query of spaces is not a filter"
        );
    }

    /// The word the removed card was built from. 管理 was its buttons and nothing else on the page
    /// is called that, so it matching no card at all is what says the card is gone rather than
    /// merely renamed — the other words it carried (订阅, 规则, 日志) belong to honest rows now:
    /// 流量走向 offers 规则模式, and 诊断与关于 counts rules and DNS entries.
    #[test]
    fn the_link_card_took_its_word_with_it() {
        assert!(
            SettingsSection::ALL
                .iter()
                .all(|section| !section.visible("管理")),
            "something still answers to 管理: {:?}",
            SettingsSection::ALL
                .iter()
                .filter(|section| section.visible("管理"))
                .collect::<Vec<_>>()
        );
    }

    /// The query is matched inside the card's words, never the other way round: typing a whole
    /// sentence must find nothing rather than whatever its first word names.
    #[test]
    fn a_longer_query_narrows_instead_of_loosening() {
        assert_eq!(
            visible_settings_sections("诊断"),
            vec![SettingsSection::About]
        );
        assert!(visible_settings_sections("诊断 内核 版本 全部").is_empty());
    }

    #[test]
    fn a_query_is_compared_trimmed_and_lowercased() {
        assert_eq!(search_keyword("  TUN "), "tun");
        assert!(SettingsSection::Scope.visible(&search_keyword("  TUN ")));
    }

    /// Everything the search cannot find empties the page, which is the state the page has to
    /// announce rather than leave blank.
    #[test]
    fn a_word_no_card_claims_shows_nothing() {
        assert!(visible_settings_sections("打印机").is_empty());
    }

    /// 启动与终端 holds the login item and nothing else, so on a platform with no login item
    /// the card is a heading over an empty box. That is what a phone was being shown: the row
    /// was correctly withheld by `is_supported` and the heading was drawn regardless.
    ///
    /// The web channel is the case that makes this more than a phone bug. A browser build is
    /// `!is_phone()` and has no login item either, so gating the card on the platform would
    /// have left the empty card on screen there. It is gated on `autostart::SUPPORTED`, which
    /// is the flag the row obeys, so card and row cannot disagree on any target.
    #[test]
    fn a_card_with_no_row_is_not_drawn() {
        // Desktop: login item exists, card exists.
        assert!(SettingsSection::Session.available(true, true));
        // Phone and web: no login item, so no card — and no search hit for its words either.
        assert!(!SettingsSection::Session.available(false, true));
        assert!(!SettingsSection::Session.visible_on("启动与终端", true, false, true));
        assert!(!SettingsSection::Session.visible_on("", true, false, true));
        assert!(!SettingsSection::Session.visible_on("登录项", false, false, true));
        // Every other card survives everywhere: they hold rows no platform withholds.
        for section in SettingsSection::ALL {
            if section == SettingsSection::Session {
                continue;
            }
            assert!(
                section.available(false, true),
                "{section:?} vanished with no login item"
            );
            assert!(
                section.available(true, true),
                "{section:?} missing on a desktop"
            );
        }
    }

    #[test]
    fn easy_tier_is_offered_only_where_a_native_core_can_run() {
        assert!(SettingsSection::EasyTier.available(false, true));
        assert!(!SettingsSection::EasyTier.available(false, false));
        assert!(SettingsSection::EasyTier.visible_on("mesh", true, false, true));
        assert!(!SettingsSection::EasyTier.visible_on("mesh", true, false, false));
    }

    /// The request gate mirrors the card gate: a desktop keeps the typed
    /// settings in the profile but starts no overlay from them, while a phone
    /// passes them through untouched. The gate reads the compile-time constant
    /// (like `connection_custom_rules` reads `process_rules_supported`), so the
    /// assertion branches on it rather than pretending a desktop binary can
    /// answer for a phone.
    #[test]
    fn a_request_carries_easy_tier_only_where_the_card_is_offered() {
        let typed = EasyTierSettings {
            enabled: true,
            network_name: "office".into(),
            peers: vec!["tcp://198.51.100.10:11010".into()],
            ..EasyTierSettings::default()
        };
        let gated = easy_tier_for_request(typed.clone());
        assert_eq!(gated.enabled, EASY_TIER_SUPPORTED);
        // Whatever the platform, the rest of the settings survive the gate:
        // nothing erases what a profile already holds.
        assert_eq!(gated.network_name, typed.network_name);
        assert_eq!(gated.peers, typed.peers);
    }

    #[test]
    fn easy_tier_drafts_are_trimmed_and_keep_their_order() {
        assert_eq!(
            easy_tier_lines(" tcp://one:11010\n\nudp://two:11010 \n"),
            vec!["tcp://one:11010", "udp://two:11010"]
        );
    }

    #[test]
    fn an_enabled_easy_tier_network_needs_a_name_peer_and_valid_cidrs() {
        let mut settings = EasyTierSettings {
            enabled: true,
            network_name: "office".into(),
            peers: vec!["tcp://198.51.100.10:11010".into()],
            ipv4: "10.144.0.10/24".into(),
            ..EasyTierSettings::default()
        };
        assert_eq!(easy_tier_problem(&settings), None);

        settings.network_name.clear();
        assert_eq!(
            easy_tier_problem(&settings),
            Some("请填写 EasyTier 网络名称")
        );
        settings.network_name = "office".into();
        settings.peers.clear();
        assert_eq!(
            easy_tier_problem(&settings),
            Some("至少填写一个 EasyTier 对端")
        );
        settings.peers.push("tcp://198.51.100.10:11010".into());
        settings.ipv4 = "10.144.0.10".into();
        assert_eq!(
            easy_tier_problem(&settings),
            Some("EasyTier IPv4 必须是带前缀的地址，如 10.144.0.10/24")
        );
        settings.ipv4 = "10.144.0.10/24".into();
        settings.routes = vec!["10.144.0.0/24".into(), "not-a-route".into()];
        assert_eq!(
            easy_tier_problem(&settings),
            Some("EasyTier 路由必须是 CIDR，如 10.144.0.0/24")
        );

        settings.enabled = false;
        assert_eq!(easy_tier_problem(&settings), None);
    }

    #[test]
    fn the_easy_tier_fold_counts_what_it_hides() {
        let settings = EasyTierSettings {
            peers: vec!["tcp://one:11010".into(), "udp://two:11010".into()],
            routes: vec!["10.144.0.0/24".into()],
            ..EasyTierSettings::default()
        };
        assert_eq!(easy_tier_summary(&settings, ZH), "对端 2 · 网段 1");
        assert_eq!(
            easy_tier_summary(&settings, crate::i18n::Lang::English),
            "Peers 2 · routes 1"
        );
    }

    /// A phone's 接管方式 holds 允许局域网连接 and nothing else, so it must stop answering to
    /// the two words whose rows a phone does not draw. Search finding a card for a control the
    /// card does not contain is the same defect as the empty card above, one level down.
    #[test]
    fn a_phone_searches_the_controls_it_actually_draws() {
        let scope = SettingsSection::Scope;
        // A desktop answers to all of it, as it always has.
        for word in ["tun", "系统代理", "权限", "局域网"] {
            assert!(
                scope.visible_on(word, false, true, true),
                "a desktop lost {word}"
            );
        }
        // A phone keeps the row it still draws, and drops the words for the rows it does not.
        assert!(scope.visible_on("局域网", true, false, true));
        assert!(scope.visible_on("接管方式", true, false, true));
        for word in ["tun", "系统代理", "权限"] {
            assert!(
                !scope.visible_on(word, true, false, true),
                "a phone offered {word}, which it has no control for"
            );
        }
        // And it keeps the card: 允许局域网连接 is the listener's bind address, which a phone
        // genuinely chooses.
        assert!(scope.available(false, true));
    }

    /// A phone never runs the desktop's TUN pre-flight, whatever its profile says.
    ///
    /// This is the one that actually stopped a phone connecting. The pre-flight raises a
    /// privileged helper that exists only on desktops, and the backend says so on Android; a
    /// profile holding `tun_enabled: true` — set here before the row was withheld, or synced in
    /// from a desktop — made 启动代理 fail with 准备 TUN 权限失败，内核未启动 and start nothing.
    /// Hiding the switch alone would not have fixed that, because the flag is persisted.
    #[test]
    fn a_phone_never_asks_for_the_tun_helper() {
        assert!(
            asks_for_tun_helper(true, false),
            "a desktop lost its TUN prompt"
        );
        assert!(!asks_for_tun_helper(false, false));
        assert!(
            !asks_for_tun_helper(true, true),
            "a phone was sent to the desktop helper"
        );
        assert!(!asks_for_tun_helper(false, true));
    }

    fn process(name: &str, path: Option<&str>) -> api::RunningProcess {
        api::RunningProcess {
            pid: 42,
            name: name.to_owned(),
            exe_path: path.map(str::to_owned),
        }
    }

    #[test]
    fn a_name_rule_takes_the_name_and_a_path_rule_the_path() {
        let telegram = process(
            "Telegram",
            Some("/Applications/Telegram.app/Contents/MacOS/Telegram"),
        );
        assert_eq!(
            process_rule_value(&telegram, CustomRuleMatch::ProcessName),
            "Telegram"
        );
        assert_eq!(
            process_rule_value(&telegram, CustomRuleMatch::ProcessPath),
            "/Applications/Telegram.app/Contents/MacOS/Telegram"
        );
        // A domain rule is not this picker's business, but it must not come back empty either.
        assert_eq!(
            process_rule_value(&telegram, CustomRuleMatch::Domain),
            "Telegram"
        );
    }

    /// Where the OS reports no path, a path rule still gets the only name there is: an empty
    /// field would be a worse answer than a partial one, and the user can see what landed.
    #[test]
    fn a_process_without_a_reported_path_falls_back_to_its_name() {
        let bare = process("kernel_task", None);
        assert_eq!(
            process_rule_value(&bare, CustomRuleMatch::ProcessPath),
            "kernel_task"
        );
        let blank = process("loginwindow", Some("   "));
        assert_eq!(
            process_rule_value(&blank, CustomRuleMatch::ProcessPath),
            "loginwindow"
        );
    }

    #[test]
    fn a_process_is_found_by_name_or_by_path() {
        let telegram = process(
            "Telegram",
            Some("/Applications/Telegram.app/Contents/MacOS/Telegram"),
        );
        assert!(process_matches(&telegram, "tele"));
        assert!(process_matches(&telegram, "macos"));
        assert!(!process_matches(&telegram, "safari"));
        assert!(process_matches(&telegram, ""));
    }
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use api::SyncConfig;

    fn webdav() -> SyncConfig {
        SyncConfig {
            enabled: true,
            provider: api::SyncProviderKind::WebDav,
            webdav_endpoint: "https://dav.example.test/dav".to_owned(),
            path: "kitty-pro-sync.json".to_owned(),
            username: "hezz".to_owned(),
            password: "app-pass".to_owned(),
            ..SyncConfig::default()
        }
    }

    fn s3() -> SyncConfig {
        SyncConfig {
            enabled: true,
            provider: api::SyncProviderKind::S3,
            bucket: "kitty".to_owned(),
            access_key: "AKIA".to_owned(),
            secret_key: "shh".to_owned(),
            path: "backups/kitty.json".to_owned(),
            ..SyncConfig::default()
        }
    }

    /// A blank path would write to the storage root and a blank address cannot be dialled at
    /// all; both are knowable before the request, so the button parks and names the field.
    #[test]
    fn an_incomplete_target_names_the_field_that_is_missing() {
        let form = SyncProviderForm::WebDav;
        assert_eq!(sync_target_incomplete(form, &webdav()), None);

        let mut no_path = webdav();
        no_path.path = "  ".to_owned();
        assert_eq!(sync_target_incomplete(form, &no_path), Some("远程路径"));

        let mut no_address = webdav();
        no_address.webdav_endpoint = String::new();
        assert_eq!(
            sync_target_incomplete(form, &no_address),
            Some("WebDAV 地址")
        );

        let mut no_password = webdav();
        no_password.password = String::new();
        assert_eq!(
            sync_target_incomplete(form, &no_password),
            Some("用户名 / 密码")
        );
    }

    /// S3's blank endpoint is a real answer — it means AWS — so it must not be reported as
    /// missing the way a blank WebDAV address is.
    #[test]
    fn s3_treats_a_blank_endpoint_as_aws() {
        assert_eq!(sync_target_incomplete(SyncProviderForm::S3, &s3()), None);

        let mut no_keys = s3();
        no_keys.secret_key = String::new();
        assert_eq!(
            sync_target_incomplete(SyncProviderForm::S3, &no_keys),
            Some("Access Key / Secret Key")
        );
    }

    /// The closed fold has to answer "what is in there" without opening. The host and the path
    /// are the two facts that identify a target, and neither is a secret.
    #[test]
    fn a_folded_target_summarises_itself_without_a_secret() {
        assert_eq!(
            sync_target_summary(SyncProviderForm::WebDav, &webdav(), ZH),
            "WebDAV · dav.example.test /kitty-pro-sync.json"
        );
        // S3's blank endpoint is AWS, which the line says out loud rather than leaving blank.
        assert_eq!(
            sync_target_summary(SyncProviderForm::S3, &s3(), ZH),
            "S3 兼容 · AWS /backups/kitty.json"
        );
        let with_address = SyncConfig {
            s3_endpoint: "https://s3.example.com/bucket/prefix".to_owned(),
            ..s3()
        };
        assert_eq!(
            sync_target_summary(SyncProviderForm::S3, &with_address, ZH),
            "S3 兼容 · s3.example.com /backups/kitty.json"
        );

        // The password is the value a summary must never quote, and it is set on both fixtures.
        let with_secrets = SyncConfig {
            secret_key: "super-secret".to_owned(),
            password: "app-pass".to_owned(),
            ..webdav()
        };
        let line = sync_target_summary(SyncProviderForm::WebDav, &with_secrets, ZH);
        assert!(
            !line.contains("super-secret") && !line.contains("app-pass"),
            "the folded line quoted a credential: {line}"
        );
    }

    /// An empty form must not read as a configured one: a bare provider name over nothing typed
    /// would claim a destination that does not exist, and a half-filled form has to say which
    /// half — the same words that park the remote buttons, so the two can never disagree.
    #[test]
    fn a_folded_target_says_when_there_is_nothing_to_dial() {
        assert_eq!(
            sync_target_summary(SyncProviderForm::S3, &SyncConfig::default(), ZH),
            "尚未填写"
        );

        // S3's blank endpoint means AWS, so it is named as a destination rather than a gap.
        let mut aws = s3();
        aws.s3_endpoint = String::new();
        assert_eq!(
            sync_target_summary(SyncProviderForm::S3, &aws, ZH),
            "S3 兼容 · AWS /backups/kitty.json"
        );

        // A WebDAV address with no credentials: the address shows, and the gap is named.
        let mut no_login = webdav();
        no_login.password = String::new();
        assert_eq!(
            sync_target_summary(SyncProviderForm::WebDav, &no_login, ZH),
            "WebDAV · dav.example.test /kitty-pro-sync.json（缺 用户名 / 密码）"
        );
    }

    /// The summary line is one line wide, so it keeps the host and drops the directories a
    /// pasted URL carries. A bare host still reads, and a malformed paste degrades to the whole
    /// string rather than to nothing.
    #[test]
    fn a_summary_keeps_the_host_and_drops_the_rest_of_the_url() {
        assert_eq!(
            sync_address_host("https://dav.example.test/dav/files/user"),
            "dav.example.test"
        );
        assert_eq!(sync_address_host("s3.example.com"), "s3.example.com");
        assert_eq!(sync_address_host("https://"), "https://");
    }

    /// Switching providers shows a different field set, and each set writes a different stored
    /// field: this is the pairing that must never invert.
    #[test]
    fn each_provider_offers_only_its_own_fields() {
        let webdav_fields: Vec<SyncField> = SyncProviderForm::WebDav
            .fields()
            .into_iter()
            .map(|spec| spec.field)
            .collect();
        assert_eq!(
            webdav_fields,
            vec![SyncField::Username, SyncField::Password]
        );

        let s3_fields: Vec<SyncField> = SyncProviderForm::S3
            .fields()
            .into_iter()
            .map(|spec| spec.field)
            .collect();
        assert_eq!(
            s3_fields,
            vec![
                SyncField::Bucket,
                SyncField::Region,
                SyncField::AccessKey,
                SyncField::SecretKey
            ]
        );
    }

    /// The secret fields are the ones that hide what is typed. Marking an address as secret would
    /// make it unreadable while typing; marking a token as plain is a leak.
    #[test]
    fn only_the_two_secrets_are_masked() {
        let masked: Vec<SyncField> = [SyncProviderForm::WebDav, SyncProviderForm::S3]
            .into_iter()
            .flat_map(|form| form.fields())
            .filter(|spec| spec.secret)
            .map(|spec| spec.field)
            .collect();
        assert_eq!(masked, vec![SyncField::Password, SyncField::SecretKey]);
    }

    /// Read and write have to agree on which slot each variant owns, or a typed value lands in a
    /// different field than the one it was typed into.
    #[test]
    fn every_field_round_trips_through_its_own_slot() {
        let all = [
            SyncField::WebDavEndpoint,
            SyncField::S3Endpoint,
            SyncField::Path,
            SyncField::Username,
            SyncField::Password,
            SyncField::Bucket,
            SyncField::Region,
            SyncField::AccessKey,
            SyncField::SecretKey,
        ];
        for field in all {
            let mut config = SyncConfig::default();
            field.write(&mut config, "written");
            assert_eq!(field.read(&config), "written", "{field:?} read elsewhere");
            for other in all {
                let holds_what_was_written = other.read(&config) == "written";
                assert_eq!(
                    holds_what_was_written,
                    other == field,
                    "{field:?} wrote into {other:?}"
                );
            }
        }
    }

    #[test]
    fn a_field_write_leaves_the_others_alone() {
        let mut config = webdav();
        SyncField::Region.write(&mut config, "eu-west-1");
        assert_eq!(config.region, "eu-west-1");
        assert_eq!(config.username, "hezz");
        assert_eq!(config.password, "app-pass");
        assert_eq!(config.webdav_endpoint, "https://dav.example.test/dav");
    }

    /// Synced, pending and off are three different answers to "is my other device current", and
    /// reading an off card as 已同步 is the one that sends the user away wrong.
    #[test]
    fn the_status_distinguishes_off_from_never_run_from_synced() {
        assert_eq!(SyncStatus::Synced(1_700_000_000).label(), "已同步");
        assert_eq!(SyncStatus::Pending.label(), "待同步");
        assert_eq!(SyncStatus::Disabled.label(), "未启用");
        assert_eq!(SyncStatus::Loading.label(), "读取中");
        assert_ne!(SyncStatus::Pending.tint(), SyncStatus::Disabled.tint());
    }

    #[test]
    fn the_age_is_said_in_the_unit_the_user_thinks_in() {
        let now = 1_700_000_000;
        assert_eq!(
            SyncStatus::Synced(now - 10).since_label(now, ZH).as_deref(),
            Some("刚刚")
        );
        assert_eq!(
            SyncStatus::Synced(now - 7_200)
                .since_label(now, ZH)
                .as_deref(),
            Some("2 小时前")
        );
        assert_eq!(
            SyncStatus::Synced(now - 3 * 86_400)
                .since_label(now, ZH)
                .as_deref(),
            Some("3 天前")
        );
        // A clock that went backwards (an NTP correction) must not print a huge age.
        assert_eq!(
            SyncStatus::Synced(now + 500)
                .since_label(now, ZH)
                .as_deref(),
            Some("刚刚")
        );
        assert_eq!(SyncStatus::Pending.since_label(now, ZH), None);
    }

    #[test]
    fn the_pull_summary_counts_both_sides() {
        let remote = Some(SyncCounts {
            remote_subscriptions: 4,
            remote_rules: 9,
        });
        assert_eq!(
            pull_confirm_summary(remote, 2, 3, ZH),
            "将用远端 4 个订阅 / 9 条规则替换本机 2 个订阅 / 3 条规则"
        );
    }

    /// The remote has not been read yet, so its size is unknown. Saying "0 个订阅" here would
    /// tell the user the remote is empty seconds before overwriting their work with it.
    #[test]
    fn an_unread_remote_says_unknown_rather_than_zero() {
        let summary = pull_confirm_summary(None, 2, 3, ZH);
        assert!(summary.contains("需下载后确认"), "{summary}");
        assert!(!summary.contains("远端 0"), "{summary}");
    }

    /// A remote document from before the DNS section shipped carries no DNS list at all, which is
    /// not the same fact as "the remote has none": the first keeps the local list, the second
    /// empties it.
    #[test]
    fn a_remote_without_dns_says_so_rather_than_reporting_zero() {
        assert_eq!(
            sync_result_clause(3, 5, Some(0), ZH),
            "已同步 3 个订阅、5 条分流规则、0 条专用 DNS"
        );
        assert!(sync_result_clause(3, 5, None, ZH).contains("远端未含专用 DNS（保留本机）"));
    }

    /// The backend refuses a stale push in ETag and baseline language. Nobody can act on that, so
    /// each known shape is mapped onto the move that resolves it and flagged as a conflict, which
    /// is what opens the panel with the two buttons.
    #[test]
    fn a_backend_refusal_becomes_a_move_the_user_can_take() {
        let (friendly, conflict) = classify_sync_error("远端文件已被其他设备修改");
        assert!(conflict);
        assert!(friendly.contains("下载覆盖本机"), "{friendly}");

        let (_, conflict) = classify_sync_error("If-Match failed: no ETag returned");
        assert!(conflict);

        let (_, conflict) = classify_sync_error("本机尚无同步基线");
        assert!(conflict);

        let (_, conflict) = classify_sync_error("remote revision mismatch");
        assert!(conflict);
    }

    /// Anything else is an ordinary failure and must stay one: raising a panel for a DNS
    /// resolution error would offer 覆盖远端 as the cure for a problem it cannot fix.
    #[test]
    fn an_ordinary_failure_stays_ordinary() {
        let (friendly, conflict) = classify_sync_error("连接超时");
        assert!(!conflict);
        assert_eq!(friendly, "连接超时");
    }

    /// Both providers' field sets must be reachable from the stored kind, or switching to a
    /// provider leaves its fields hidden and its values uneditable.
    #[test]
    fn the_form_follows_the_stored_provider() {
        assert_eq!(
            SyncProviderForm::from_kind(api::SyncProviderKind::S3),
            SyncProviderForm::S3
        );
        assert_eq!(
            SyncProviderForm::from_kind(api::SyncProviderKind::WebDav),
            SyncProviderForm::WebDav
        );
        assert_eq!(SyncProviderForm::S3.label(), "S3 兼容");
    }

    /// The sync card is findable, and it is the only card that answers to 云同步.
    #[test]
    fn the_sync_card_is_what_a_search_for_sync_finds() {
        assert_eq!(
            visible_settings_sections("云同步"),
            vec![SettingsSection::Sync]
        );
        assert_eq!(
            visible_settings_sections("webdav"),
            vec![SettingsSection::Sync]
        );
        assert!(SettingsSection::Sync.visible("冲突"));
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;
    use api::update::{AppRelease, AppUpdateState, AppUpdateStatus};

    fn status(state: AppUpdateState, snoozed: bool) -> AppUpdateStatus {
        AppUpdateStatus {
            state,
            current_version: "0.1.0".to_owned(),
            latest: Some(AppRelease {
                version: "9.9.9".to_owned(),
                title: "v9.9.9".to_owned(),
                url: "https://github.example.test/releases/9.9.9".to_owned(),
                notes: None,
                published_at: None,
                prerelease: false,
                asset: None,
                asset_size: 0,
                asset_url: None,
            }),
            last_check_at: 1_700_000_000,
            snoozed,
            target: "desktop · macos · aarch64".to_owned(),
            error: None,
            can_install: true,
            server_time: 1_700_000_060,
        }
    }

    /// The platform rule the card and the store both read: a phone installs through
    /// Android's own installer, a desktop replaces itself. Asserted against this
    /// binary's own `cfg!` so a rename of the constant cannot leave the card and
    /// the store disagreeing about which one they are.
    #[test]
    fn the_install_path_rule_matches_the_platform_it_names() {
        assert_eq!(
            update_installs_through_system(),
            cfg!(target_os = "android"),
            "the constant is the platform's answer, not a second opinion"
        );
    }

    /// A check that has not answered yet and a check that answered "you are current" are
    /// different facts, and the badge must not blur them: 已是最新 printed before anything was
    /// read is the claim that keeps someone off a fix.
    #[test]
    fn an_unread_card_never_claims_the_build_is_current() {
        assert_eq!(
            update_badge_label(AppUpdateState::UpToDate, false, false, false),
            "读取中"
        );
        assert_eq!(
            update_badge_label(AppUpdateState::Idle, false, true, false),
            "尚未检查"
        );
        assert_eq!(
            update_badge_label(AppUpdateState::UpToDate, false, true, false),
            "已是最新"
        );
    }

    /// While a check is running the badge says so whatever the previous answer was, and a
    /// dismissed release stops being announced — otherwise the header reads 有更新 over a card
    /// whose button the user already pressed.
    #[test]
    fn checking_and_snoozing_outrank_the_stored_state() {
        assert_eq!(
            update_badge_label(AppUpdateState::Available, true, true, false),
            "检查中"
        );
        assert_eq!(
            update_badge_label(AppUpdateState::Available, false, true, true),
            "已忽略"
        );
        assert_eq!(
            update_badge_label(AppUpdateState::Available, false, true, false),
            "有更新"
        );
        assert_eq!(
            update_badge_label(AppUpdateState::Failed, false, true, false),
            "检查失败"
        );
    }

    /// The state shown is the backend's answer when there is one; only its absence falls through
    /// to the transport failure, and only the absence of both reads as "not asked yet".
    #[test]
    fn an_answer_outranks_a_transport_failure() {
        let answer = status(AppUpdateState::Available, false);
        assert_eq!(
            update_display_state(Some(&answer), Some("timeout")),
            AppUpdateState::Available
        );
        assert_eq!(
            update_display_state(None, Some("timeout")),
            AppUpdateState::Failed
        );
        assert_eq!(update_display_state(None, None), AppUpdateState::Idle);
    }

    /// A release the user declined is not an update to act on, and an answer with no release at
    /// all must not be treated as one either.
    #[test]
    fn only_an_undismissed_release_is_actionable() {
        assert!(update_is_actionable(Some(&status(
            AppUpdateState::Available,
            false
        ))));
        assert!(!update_is_actionable(Some(&status(
            AppUpdateState::Available,
            true
        ))));
        assert!(!update_is_actionable(Some(&status(
            AppUpdateState::UpToDate,
            false
        ))));
        assert!(!update_is_actionable(None));
    }

    #[test]
    fn an_age_uses_the_largest_unit_that_still_reads_as_recent() {
        assert_eq!(relative_age(0, ZH), "刚刚");
        assert_eq!(relative_age(45, ZH), "45 秒前");
        assert_eq!(relative_age(120, ZH), "2 分钟前");
        assert_eq!(relative_age(7_200, ZH), "2 小时前");
        assert_eq!(relative_age(172_800, ZH), "2 天前");
        // One hour reads in minutes rather than as "0 小时前".
        assert_eq!(relative_age(3_600, ZH), "1 小时前");
    }

    /// `then == 0` means "never", not the epoch; `now == 0` means the answering clock is unknown
    /// and no age can be stated at all.
    #[test]
    fn never_is_not_the_epoch() {
        assert_eq!(age_label(0, 1_700_000_000, ZH).as_deref(), Some("从未检查"));
        assert_eq!(age_label(1_700_000_000, 0, ZH), None);
        assert_eq!(age_label(0, 0, ZH), None);
        assert_eq!(
            age_label(1_700_000_000 - 120, 1_700_000_000, ZH).as_deref(),
            Some("2 分钟前")
        );
    }

    /// A clock that moved backwards must not print an absurd age.
    #[test]
    fn a_future_stamp_does_not_underflow() {
        assert_eq!(
            age_label(1_700_000_500, 1_700_000_000, ZH).as_deref(),
            Some("刚刚")
        );
    }

    /// With no clock to measure against the row still has to explain itself, rather than showing
    /// an empty subtitle under a switch the user is deciding about.
    #[test]
    fn the_auto_check_row_always_says_something() {
        assert_eq!(
            auto_check_label(false, 1_700_000_000, 1_700_000_060, ZH),
            "仅手动检查，启动时不再联网"
        );
        assert_eq!(
            auto_check_label(true, 1_700_000_000, 1_700_000_060, ZH),
            "每天一次 · 1 分钟前"
        );
        assert_eq!(auto_check_label(true, 0, 0, ZH), "每天一次 · 启动时检查");
    }

    /// Titles are whatever the publisher typed. When the title already is the version, printing
    /// both reads "v1.0.9 / v1.0.9 · 13 天前".
    #[test]
    fn the_release_line_drops_a_version_the_title_already_gave() {
        assert_eq!(
            release_subtitle("v1.0.9", "1.0.9", "13 天前".to_owned()),
            "13 天前"
        );
        assert_eq!(
            release_subtitle("V1.0.9", "1.0.9", "13 天前".to_owned()),
            "13 天前"
        );
        assert_eq!(
            release_subtitle("October build", "1.0.9", "13 天前".to_owned()),
            "v1.0.9 · 13 天前"
        );
    }

    /// A notice is for something to act on. A card that says 已是最新 needs no interruption, and
    /// a release the user already declined must not ask a second time.
    #[test]
    fn only_an_undismissed_release_is_announced() {
        let available = status(AppUpdateState::Available, false);
        assert_eq!(
            update_announcement(None, Some(&available)).as_deref(),
            Some("9.9.9")
        );
        assert_eq!(
            update_announcement(None, Some(&status(AppUpdateState::UpToDate, false))),
            None
        );
        assert_eq!(
            update_announcement(None, Some(&status(AppUpdateState::Available, true))),
            None
        );
        assert_eq!(update_announcement(None, None), None);
    }

    /// The daily re-check finds the same release every time it runs. Without this the same notice
    /// would arrive on every launch of the same week, which is how a reminder becomes the thing
    /// the user learns to dismiss without reading.
    #[test]
    fn one_release_is_announced_once() {
        let available = status(AppUpdateState::Available, false);
        assert_eq!(
            update_announcement(Some("9.9.9"), Some(&available)),
            None,
            "the announced release was announced again"
        );
        // A newer release after the one already dismissed does earn a notice.
        assert_eq!(
            update_announcement(Some("9.9.8"), Some(&available)).as_deref(),
            Some("9.9.9")
        );
    }

    /// The card answers to what a user types after an announcement, and to nothing else — 关于
    /// belongs to the about card, and two cards claiming it would both surface on one query.
    #[test]
    fn the_update_card_answers_to_update_words_only() {
        assert!(visible_settings_sections("更新").contains(&SettingsSection::Updates));
        assert_eq!(
            visible_settings_sections("github"),
            vec![SettingsSection::Updates]
        );
        assert!(SettingsSection::Updates.visible("忽略"));
        assert!(!SettingsSection::Updates.visible("webdav"));
        assert!(visible_settings_sections("关于").contains(&SettingsSection::About));
    }

    /// The restore is the user's decision first: off means nothing happens, whatever else is
    /// true.
    #[test]
    fn the_restore_stands_down_when_not_asked_for() {
        assert_eq!(
            restore_on_login_decision(false, false, false, false),
            RestoreOnLogin::Off
        );
        // Even with the system-proxy switch on: that switch only decides what a start does,
        // and a start that was never authorised happens nowhere.
        assert_eq!(
            restore_on_login_decision(false, false, false, true),
            RestoreOnLogin::Off
        );
    }

    /// A launch over a running core is not a failed start to retry: the core is up, so the
    /// restore has nothing to do and must not start a second one.
    #[test]
    fn a_running_core_needs_no_restore() {
        assert_eq!(
            restore_on_login_decision(true, true, false, false),
            RestoreOnLogin::Off
        );
        assert_eq!(
            restore_on_login_decision(true, true, true, true),
            RestoreOnLogin::Off
        );
    }

    /// TUN at login means the helper's prompt, and a prompt at login is a dialog in front of
    /// nobody. The restore stands down and says why, rather than hanging on an authorization
    /// window the user cannot see or answer.
    #[test]
    fn tun_skips_the_restore_rather_than_prompting() {
        assert_eq!(
            restore_on_login_decision(true, false, true, false),
            RestoreOnLogin::SkippedTun
        );
        // The system-proxy switch does not change that: the skip is about the start itself,
        // which never happens.
        assert_eq!(
            restore_on_login_decision(true, false, true, true),
            RestoreOnLogin::SkippedTun
        );
    }

    /// The happy path carries the user's system-proxy choice through untouched: the switch
    /// decides, the sentinel decides whether there is anything to restore, and this function
    /// only ever passes the choice on.
    #[test]
    fn the_restore_starts_and_passes_the_proxy_choice_on() {
        assert_eq!(
            restore_on_login_decision(true, false, false, false),
            RestoreOnLogin::Start {
                restore_system_proxy: false
            }
        );
        assert_eq!(
            restore_on_login_decision(true, false, false, true),
            RestoreOnLogin::Start {
                restore_system_proxy: true
            }
        );
    }

    /// The retry plan outlives a slow boot without outliving it by much: the delays grow, and
    /// the last one is still minutes rather than hours.
    #[test]
    fn the_restore_retries_grow_and_stop() {
        assert!(RESTORE_RETRY_DELAYS.len() >= 2);
        for pair in RESTORE_RETRY_DELAYS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "retry delays must grow: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
        let total: std::time::Duration = RESTORE_RETRY_DELAYS.iter().sum();
        assert!(
            total < std::time::Duration::from_secs(10 * 60),
            "the whole retry window should stay under ten minutes, got {total:?}"
        );
    }
}
