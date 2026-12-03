use super::panels::{drift_panel, evidence_column, hooks_panel, removal_bar, shims_bar};
use super::*;

impl Render for AppState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let summary = self.summary.clone();
        let status = self.status_line.clone();
        // selected 是 results 索引；排序/筛选后行位置会变，必须按 index 查找而非按位置取
        let selected_row = self
            .selected
            .and_then(|i| row_by_index(&self.rows, i).cloned());
        let rows = self.rows.clone();
        let loading = self.loading;
        let verdict_filter = self.verdict_filter;
        let manager_filter = self.manager_filter;
        let managers = manager_counts(&self.results);
        let envs = self.detected_envs.clone();
        let sort_key = self.sort_key;
        let sort_dir = self.sort_dir;
        let etw_on = self.etw_on;
        let warnings = self.warnings.clone();
        let since_days = self.since_days;
        let ignored = self.ignored.clone();
        let panel = self.right_panel;
        let orphan_shims = self.orphan_shims.clone();
        let shim_confirm = self.shim_confirm;
        let shim_removing = self.shim_removing;
        let shim_status = self.shim_status.clone();
        let snapshots = self.snapshots.clone();
        let drift_old = self.drift_old.clone();
        let drift_new = self.drift_new.clone();
        let drift_result = self.drift_result.clone();
        let drift_busy = self.drift_busy;
        let hooks_status = self.hooks_status.clone();
        let hooks_busy = self.hooks_busy;
        let hooks_confirm = self.hooks_confirm;
        let hooks_feedback = self.hooks_feedback.clone();
        // 卸载操作条数据：勾选数、合计大小（有未知就整个不显示）、非「未用」档提示
        let removal_count = self.removal_selected.len();
        let mut size_total = 0u64;
        let mut size_known = removal_count > 0;
        let mut non_unused = 0usize;
        for (i, r) in self.results.iter().enumerate() {
            if self.removal_selected.contains(&i) {
                if r.verdict != Verdict::Unused {
                    non_unused += 1;
                }
                match r.package.size_bytes {
                    Some(b) => size_total += b,
                    None => size_known = false,
                }
            }
        }
        let size_note = if removal_count > 0 && size_known {
            format!("，合计 {:.1} MB", size_total as f64 / 1024.0 / 1024.0)
        } else {
            String::new()
        };
        let removal_confirm = self.removal_confirm;
        let removing = self.removing;
        let removal_status = self.removal_status.clone();
        // 捕获自身句柄，供事件闭包更新状态（GPUI 0.3.12 惯用模式）
        let this = cx.entity();

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x14171b))
            .text_color(rgb(0xe3e6ea))
            .child(title_bar(status, self.capture_status))
            .child(dashboard(&summary, verdict_filter, this.clone()))
            .child(manager_bar(&managers, manager_filter, this.clone()))
            // 检测环境行（多环境时才出现）：npm prefix / python 解释器一览
            .children(env_bar(&envs))
            .child(toolbar(
                since_days,
                verdict_filter,
                &ignored,
                panel,
                self.row_filter,
                self.view_counts,
                this.clone(),
            ))
            // 审计警告不再横贯顶部：已按 [tag] 归入右栏「信号与诊断」的对应信号组下方
            // 卸载残骸操作条（有残骸才出现）：两步确认删除 + 重审计核验
            .when(!orphan_shims.is_empty(), |el| {
                el.child(shims_bar(
                    &orphan_shims,
                    shim_confirm,
                    shim_removing,
                    shim_status,
                    this.clone(),
                ))
            })
            // 主体：表格 + 证据面板
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(200.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .id("pkg-table")
                            .flex_1()
                            .overflow_y_scroll()
                            .child(table_header(
                                &rows,
                                sort_key,
                                sort_dir,
                                &self.removal_selected,
                                this.clone(),
                            ))
                            .children(table_rows(
                                loading,
                                &rows,
                                selected_row.as_ref().map(|x| x.index),
                                &self.removal_selected,
                                this.clone(),
                            )),
                    )
                    .child(
                        // 右栏随面板切换：证据链（默认）/ 长期对比 / 钩子管理；
                        // 证据 + 常驻信号总览可能超过一屏，允许纵向滚动
                        div()
                            .id("evidence-col")
                            .overflow_y_scroll()
                            .w(px(360.0))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .border_l_1()
                            .border_color(rgb(0x2a2f37))
                            .bg(rgb(0x181b20))
                            .p_4()
                            .child(match panel {
                                RightPanel::Evidence => evidence_column(
                                    selected_row.as_ref(),
                                    &warnings,
                                    etw_on,
                                    this.clone(),
                                ),
                                RightPanel::Drift => drift_panel(
                                    &snapshots,
                                    &drift_old,
                                    &drift_new,
                                    &drift_result,
                                    drift_busy,
                                    this.clone(),
                                ),
                                RightPanel::Hooks => hooks_panel(
                                    hooks_status.as_ref(),
                                    hooks_busy,
                                    hooks_confirm,
                                    hooks_feedback,
                                    this.clone(),
                                ),
                            }),
                    ),
            )
            // 底部卸载操作条（有勾选或刚执行完卸载时出现）
            .when(removal_count > 0 || removal_status.is_some(), |el| {
                el.child(removal_bar(
                    removal_count,
                    size_note.into(),
                    non_unused,
                    removal_confirm,
                    removing,
                    removal_status,
                    this,
                ))
            })
    }
}
