use super::*;

// --- 证据面板 ---

/// 证据面板：包名 + 档位副标题（带五档 ？）、证据卡（badge + ？）、观察期标注、
/// 忽略按钮。未选中时显示引导文案。
fn evidence_panel(row: Option<&Row>, this: Entity<AppState>) -> impl IntoElement {
    let mut col = div().flex().flex_col().gap_2().overflow_hidden();
    match row {
        Some(r) => {
            col = col
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(r.name.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(div().text_xs().text_color(rgb(0x757d87)).child(format!(
                            "{} {}（{}），置信度 {}",
                            r.manager,
                            verdict_cn(r.verdict),
                            r.verdict.as_str(),
                            r.confidence
                        )))
                        .child(help_icon(
                            "help-verdict".into(),
                            "五档判定",
                            &verdict_tiers_help(),
                        )),
                )
                // 安装位置是归属环境的铁证（多环境同名包靠它分清卸载对象）；
                // 等宽字体呈现——是文件系统路径，不是正文；path_display 在
                // 反斜杠后给断点，长路径按目录边界折行（裸串会在 C: 后碎断）
                .when_some(r.install_path.clone(), |el, p| {
                    el.child(
                        div()
                            .text_xs()
                            .font_family("Consolas")
                            .text_color(rgb(0x757d87))
                            .child(path_display(&p)),
                    )
                })
                // 依赖图的反向边：删这个包会影响谁。只列前 6 个，其余给计数。
                .when(!r.required_by.is_empty(), |el| {
                    let names: Vec<String> = r.required_by.iter().take(6).cloned().collect();
                    let suffix = if r.required_by.len() > names.len() {
                        format!(" 等 {} 个", r.required_by.len())
                    } else {
                        format!(" {} 个", r.required_by.len())
                    };
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x757d87))
                            .child(format!("被依赖：{}{suffix}", names.join(", "))),
                    )
                });
            // 窗口内执行证据的身份：会话与用户 SID。没有就不渲染——
            // history/atime 本来就不携带身份，空卡片会被误读成“采集失败”。
            if let Some(identity) = &r.identity {
                let mut card = div()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x1c2731))
                    .border_1()
                    .border_color(rgb(0x304555))
                    .text_xs()
                    .text_color(rgb(0x9fc3d9))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("使用身份"));
                if !identity.sessions.is_empty() {
                    card = card.child(format!(
                        "会话：{}",
                        identity
                            .sessions
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join("、")
                    ));
                }
                if !identity.user_sids.is_empty() {
                    card = card.child(
                        div()
                            .font_family("Consolas")
                            .child(format!("用户 SID：{}", identity.user_sids.join("、"))),
                    );
                }
                col = col.child(card);
            }
            for e in &r.evidence {
                col = col.child(evidence_card(e));
            }
            if r.evidence.is_empty() {
                col = col.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x757d87))
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0x22262d))
                        .child("审计窗口内没有查到任何使用记录。"),
                );
            }
            // 新装观察期：不是信号证据，单独一张琥珀色卡片
            if r.observation {
                col = col.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0x2b2416))
                        .border_1()
                        .border_color(rgb(0x5a4a1e))
                        .text_xs()
                        .text_color(rgb(0xd9c58a))
                        .child("新装观察期：安装不满一个观察窗口，暂不进入清理候选。"),
                );
            }
            // 忽略此包：对应 CLI --ignore（会话级）。重跑后该包整包退出审计，
            // 选中态随之清空；工具条的「已忽略」标签可随时恢复
            let name = r.name.to_string();
            col = col.child(
                div()
                    .id("ignore-this-pkg")
                    .cursor_pointer()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x2a2f37))
                    .bg(rgb(0x22262d))
                    .text_xs()
                    .text_color(rgb(0x9aa2ac))
                    .child("忽略此包（退出本次会话的审计）")
                    .on_click(
                        move |_e: &ClickEvent, _window: &mut Window, app: &mut App| {
                            // on_click 是 Fn（可多次触发），String 先复制再移交内层闭包
                            let name = name.clone();
                            this.update(app, move |state: &mut AppState, cx| {
                                if !state.ignored.iter().any(|n| n == &name) {
                                    state.ignored.push(name);
                                }
                                // 该包即将从结果中消失，选中态指向的索引会失效
                                state.selected = None;
                                state.start_audit(cx);
                                cx.notify();
                            });
                        },
                    ),
            );
        }
        None => {
            // 空态不放占位说明——下方常驻的「信号与诊断」总览即是内容
        }
    }
    col
}

/// 单条证据卡：来源 badge（源色）+ 「？」说明 + 细节文案。
fn evidence_card(e: &EvidenceLine) -> impl IntoElement {
    let (fg, bg) = source_palette(e.source);
    let (title, lines) = signal_help(e.source);
    div()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .rounded_md()
        .bg(rgb(0x22262d))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(bg)
                        .text_xs()
                        .text_color(fg)
                        .child(source_cn(e.source)),
                )
                .child(help_icon(
                    SharedString::from(format!("ev-{}", e.source.as_str())),
                    title,
                    &lines,
                )),
        )
        .child(
            div()
                .text_xs()
                .line_height(relative(1.5))
                .text_color(rgb(0xcdd3db))
                .child(e.text.clone()),
        )
}

/// 勾选卸载的悬停说明。
fn remove_help() -> Vec<&'static str> {
    vec![
        "卸载命令由 core 按包所在环境生成（与 CLI clean 同源）：pip 定位到所在解释器、npm 非 prefix 显式 --prefix，不会卸错位置。",
        "第一次点「移除所选」只进入确认态（按钮变红），再点同一按钮才执行；执行完自动重新审计核验。",
        "安全软件可能吞掉卸载进程的输出，「卸没卸掉」以审计后的清单为准——未消失的包会在这里点名。",
    ]
}

/// 底部卸载操作条：有勾选或刚执行完卸载时出现。两步确认防误删——
/// 第一次点「移除所选」只进入确认态（按钮变红、点名数量），再点同一按钮才执行。
pub(super) fn removal_bar(
    count: usize,
    size_note: SharedString,
    non_unused: usize,
    confirm: bool,
    removing: bool,
    status: Option<SharedString>,
    this: Entity<AppState>,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_5()
        .py_2()
        .border_t_1()
        .border_color(rgb(0x2a2f37))
        .bg(rgb(0x181b20))
        .when(count > 0, |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xcdd3db))
                    .child(SharedString::from(format!(
                        "已勾选 {count} 个包{size_note}"
                    ))),
            )
            .when(non_unused > 0, |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xd9c58a))
                        .child(format!("含 {non_unused} 个非「未用」档，请先核对判定依据")),
                )
            })
        })
        .child(div().flex_1())
        .children(status.map(|s| div().text_xs().text_color(rgb(0x9aa2ac)).child(s)))
        .when(!removing && count > 0, |el| {
            el.child(if confirm {
                div()
                    .id("confirm-remove")
                    .cursor_pointer()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(0xe24b4a))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0x14171b))
                    .child(SharedString::from(format!(
                        "确认移除 {count} 个包（不可撤销）"
                    )))
                    .on_click({
                        let this = this.clone();
                        move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                            this.update(app, |state: &mut AppState, cx| {
                                state.remove_selected(cx);
                                cx.notify();
                            });
                        }
                    })
            } else {
                div()
                    .id("arm-remove")
                    .cursor_pointer()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x5a3030))
                    .bg(rgb(0x22262d))
                    .text_xs()
                    .text_color(rgb(0xe24b4a))
                    .child("移除所选")
                    .on_click({
                        let this = this.clone();
                        move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                            this.update(app, |state: &mut AppState, cx| {
                                state.removal_confirm = true;
                                cx.notify();
                            });
                        }
                    })
            })
            .child(
                div()
                    .id("cancel-remove")
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(0x757d87))
                    .hover(|s| s.text_color(rgb(0x9aa2ac)))
                    .child("取消")
                    .on_click({
                        let this = this.clone();
                        move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                            this.update(app, |state: &mut AppState, cx| {
                                state.removal_selected.clear();
                                state.removal_confirm = false;
                                cx.notify();
                            });
                        }
                    }),
            )
        })
        .child(help_icon("help-remove".into(), "勾选卸载", &remove_help()))
}

/// 卸载残骸操作条（残骸存在时出现在警告横幅下方）：说明 + 两步确认删除。
/// 「残骸」= 包已卸载但启动器文件（X / X.cmd / X.ps1）仍留在 PATH 目录，
/// 敲命令会报错；删除命令与 clean 脚本的逐文件删除行同源。
pub(super) fn shims_bar(
    shims: &[OrphanShim],
    confirm: bool,
    removing: bool,
    status: Option<SharedString>,
    this: Entity<AppState>,
) -> impl IntoElement {
    let files: usize = shims.iter().map(|s| s.files.len()).sum();
    let mut names: Vec<&str> = shims.iter().map(|s| s.bin.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .px_5()
        .py_2()
        .bg(rgb(0x211c12))
        .border_b_1()
        .border_color(rgb(0x5a4a1e))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xe0af68))
                        .child("卸载残骸"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xd9c58a))
                        .child(SharedString::from(format!(
                            "{} 组 / {} 个文件：{}（包已卸载，启动器仍在 PATH 目录，敲命令会报错）",
                            shims.len(),
                            files,
                            names.join("、")
                        ))),
                )
                .child(help_icon(
                    "help-shims".into(),
                    "卸载残骸",
                    &[
                        "npm 卸载包后，全局 bin 目录里的启动器（X / X.cmd / X.ps1）可能残留。",
                        "「删除残骸文件」逐个移除（与 clean 脚本的逐文件删除行同一来源）；完成后自动重审计核验清零。",
                        "想先审阅再动手：用工具条「导出脚本」生成带逐文件删除行的 PowerShell 脚本。",
                    ],
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .children(status.map(|s| div().text_xs().text_color(rgb(0x9aa2ac)).child(s)))
                .when(!removing, |el| {
                    el.child(if confirm {
                        div()
                            .id("confirm-shims")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0xe24b4a))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x14171b))
                            .child(SharedString::from(format!(
                                "确认删除 {files} 个文件（不可撤销）"
                            )))
                            .on_click({
                                let this = this.clone();
                                move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                                    this.update(app, |state: &mut AppState, cx| {
                                        state.remove_shims(cx);
                                        cx.notify();
                                    });
                                }
                            })
                    } else {
                        div()
                            .id("arm-shims")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(0x5a3030))
                            .bg(rgb(0x22262d))
                            .text_xs()
                            .text_color(rgb(0xe24b4a))
                            .child("删除残骸文件")
                            .on_click({
                                let this = this.clone();
                                move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                                    this.update(app, |state: &mut AppState, cx| {
                                        state.shim_confirm = true;
                                        cx.notify();
                                    });
                                }
                            })
                    })
                    .child(
                        div()
                            .id("cancel-shims")
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(0x757d87))
                            .hover(|s| s.text_color(rgb(0x9aa2ac)))
                            .child("取消")
                            .on_click({
                                let this = this.clone();
                                move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                                    this.update(app, |state: &mut AppState, cx| {
                                        state.shim_confirm = false;
                                        cx.notify();
                                    });
                                }
                            }),
                    )
                }),
        )
}

/// 右栏证据链（默认面板）：判定依据逐条列出；底部常驻「信号与诊断」总览
/// （含归组的审计警告——警告随选中状态始终可见，不再横贯顶部）。
pub(super) fn evidence_column(
    selected: Option<&Row>,
    warnings: &[String],
    etw_on: bool,
    this: Entity<AppState>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xe3e6ea))
                        .child("证据链"),
                )
                .child(help_icon(
                    "help-evidence".into(),
                    "证据链",
                    &[
                        "判定依据逐条列出：每条 = 信号来源 badge + 细节 + 最近时间。",
                        "悬停每条的「？」可查看该路信号的原理、判定方式与局限。",
                        "判定规则按「活跃 → 间接 → 偶用 → 集成 → 未用」的顺序命中即停（详见副标题的「？」）。",
                    ],
                )),
        )
        .child(evidence_panel(selected, this))
        // 选中包与空态之间留出分隔，总览常驻底部
        .child(div().border_t_1().border_color(rgb(0x2a2f37)))
        .child(signal_overview(warnings, etw_on))
}

/// 长期对比面板（右栏）：月度快照两两对比，看 active/unused 两档的增删。
pub(super) fn drift_panel(
    snapshots: &[String],
    old: &Option<String>,
    new: &Option<String>,
    result: &Option<Result<Vec<DriftDiff>, String>>,
    busy: bool,
    this: Entity<AppState>,
) -> Div {
    let mut col = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xe3e6ea))
                        .child("长期对比"),
                )
                .child(help_icon(
                    "help-drift".into(),
                    "长期对比",
                    &[
                        "每月首次审计自动存一份月度快照；选两个月份对比 active / unused 两档的新增与移除。",
                        "中间档（间接 / 偶用 / 集成）随观察窗口波动，不参与对比，避免淹没真实增删。",
                        "与 CLI drift 子命令同一实现（store::drift_diff）。",
                    ],
                ))
                .child(
                    div()
                        .id("drift-refresh")
                        .cursor_pointer()
                        .text_xs()
                        .text_color(rgb(0x757d87))
                        .hover(|s| s.text_color(rgb(0x9aa2ac)))
                        .child("刷新")
                        .on_click({
                            let this = this.clone();
                            move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                                this.update(app, |state: &mut AppState, cx| {
                                    state.load_snapshots(cx);
                                    cx.notify();
                                });
                            }
                        }),
                ),
        );
    if snapshots.len() < 2 {
        col = col.child(
            div()
                .text_xs()
                .line_height(relative(1.5))
                .text_color(rgb(0x9aa2ac))
                .child("快照不足：每月首次审计自动存一份月度快照，次月起就能对比两月之间的增删。"),
        );
        return col;
    }
    col = col.child(snapshot_row(
        "旧",
        snapshots,
        old.clone(),
        true,
        this.clone(),
    ));
    col = col.child(snapshot_row(
        "新",
        snapshots,
        new.clone(),
        false,
        this.clone(),
    ));
    col = col.child(if busy {
        div()
            .id("drift-busy")
            .text_xs()
            .text_color(rgb(0x757d87))
            .child("处理中…")
    } else if old.is_some() && new.is_some() {
        div()
            .id("run-drift")
            .cursor_pointer()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(rgb(0x2a3138))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(0x7aa2f7))
            .child("对比")
            .on_click({
                let this = this.clone();
                move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                    this.update(app, |state: &mut AppState, cx| {
                        state.run_drift(cx);
                        cx.notify();
                    });
                }
            })
    } else {
        div()
            .id("drift-hint")
            .text_xs()
            .text_color(rgb(0x757d87))
            .child("各选一个旧 / 新快照后点「对比」")
    });
    match result {
        Some(Ok(diffs)) => {
            let lines = drift_lines(diffs);
            if lines.iter().all(|(_, a, r)| a == "—" && r == "—") {
                col = col.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x9aa2ac))
                        .child("两个快照之间无增删"),
                );
            }
            for (v, added, removed) in lines {
                col = col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0x1c2026))
                        .border_1()
                        .border_color(rgb(0x2a2f37))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xcdd3db))
                                .child(SharedString::from(format!("{v}档"))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x8cc26e))
                                .child(SharedString::from(format!("新增：{added}"))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xe24b4a))
                                .child(SharedString::from(format!("移除：{removed}"))),
                        ),
                );
            }
        }
        Some(Err(e)) => {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xe24b4a))
                    .child(SharedString::from(format!("对比失败：{e}"))),
            );
        }
        None => {}
    }
    col
}

/// 长期对比的一行快照芯片（旧 / 新）：点击选择，同侧再点取消；新旧不得同选。
fn snapshot_row(
    label: &'static str,
    snapshots: &[String],
    current: Option<String>,
    is_old: bool,
    this: Entity<AppState>,
) -> impl IntoElement {
    let mut row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(div().text_xs().text_color(rgb(0x757d87)).child(label));
    for s in snapshots {
        let active = current.as_deref() == Some(s.as_str());
        let s_clone = s.clone();
        let this = this.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("snap-{label}-{s}")))
                .cursor_pointer()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .border_1()
                .border_color(if active { rgb(0x33415e) } else { rgb(0x2a2f37) })
                .bg(if active { rgb(0x2a3138) } else { rgb(0x1c2026) })
                .text_xs()
                .text_color(if active { rgb(0x7aa2f7) } else { rgb(0x9aa2ac) })
                .child(s.clone())
                .on_click(move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                    let s = s_clone.clone();
                    this.update(app, move |state: &mut AppState, cx| {
                        // 新旧不得同选：同侧再点取消，撞上对面已选的月份则清对面
                        if is_old {
                            state.drift_old = if state.drift_old.as_deref() == Some(s.as_str()) {
                                None
                            } else {
                                Some(s.clone())
                            };
                            if state.drift_new == state.drift_old {
                                state.drift_new = None;
                            }
                        } else {
                            state.drift_new = if state.drift_new.as_deref() == Some(s.as_str()) {
                                None
                            } else {
                                Some(s.clone())
                            };
                            if state.drift_new == state.drift_old {
                                state.drift_old = None;
                            }
                        }
                        state.drift_result = None;
                        cx.notify();
                    });
                }),
        );
    }
    row
}

/// 钩子管理面板（右栏）：安装 / 卸载 / 状态（import 级使用证据的采集端）。
pub(super) fn hooks_panel(
    status: Option<&HooksStatus>,
    busy: bool,
    confirm: bool,
    feedback: Option<SharedString>,
    this: Entity<AppState>,
) -> Div {
    let mut col = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xe3e6ea))
                        .child("钩子管理"),
                )
                .child(help_icon(
                    "help-hooks".into(),
                    "钩子管理",
                    &[
                        "钩子补上 import 级使用证据：python 经 .pth 钩子记录 import 的顶层包，node 经 NODE_OPTIONS 记录 require。",
                        "让「被脚本 / 程序调用」的包不被误判为未用；与 CLI hooks 子命令同一实现（core hooks）。",
                        "import 日志只是使用证据，清理动作不会触碰它。",
                    ],
                )),
        )
        // 反馈可能含多行（[hooks] 诊断行）：gpui 不渲染 \n，按行拆 div
        .children(feedback.map(|f| {
            div().flex().flex_col().children(
                f.lines()
                    .map(|l| div().text_xs().text_color(rgb(0x9aa2ac)).child(l.to_string()))
                    .collect::<Vec<_>>(),
            )
        }));
    match status {
        None => {
            col = col.child(div().text_xs().text_color(rgb(0x757d87)).child(if busy {
                "正在探测…"
            } else {
                "尚未探测"
            }));
        }
        Some(st) => {
            for line in hooks_lines(st) {
                col = col.child(
                    div()
                        .text_xs()
                        .line_height(relative(1.5))
                        .text_color(rgb(0xcdd3db))
                        .child(SharedString::from(line)),
                );
            }
        }
    }
    // 操作行：安装（单次点击）/ 卸载（两步确认）/ 刷新；执行中整体换为过程态
    let actions = div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .id("hooks-install")
                .cursor_pointer()
                .px_3()
                .py_1()
                .rounded_md()
                .bg(rgb(0x233a2a))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(0x8cc26e))
                .child("安装钩子")
                .on_click({
                    let this = this.clone();
                    move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                        this.update(app, |state: &mut AppState, cx| {
                            state.install_hooks(cx);
                            cx.notify();
                        });
                    }
                }),
        )
        .child(if confirm {
            div()
                .id("hooks-confirm-uninstall")
                .cursor_pointer()
                .px_3()
                .py_1()
                .rounded_md()
                .bg(rgb(0xe24b4a))
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0x14171b))
                .child("确认卸载（移除全部钩子）")
                .on_click({
                    let this = this.clone();
                    move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                        this.update(app, |state: &mut AppState, cx| {
                            state.uninstall_hooks(cx);
                            cx.notify();
                        });
                    }
                })
        } else {
            div()
                .id("hooks-arm-uninstall")
                .cursor_pointer()
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(rgb(0x5a3030))
                .bg(rgb(0x22262d))
                .text_xs()
                .text_color(rgb(0xe24b4a))
                .child("卸载钩子")
                .on_click({
                    let this = this.clone();
                    move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                        this.update(app, |state: &mut AppState, cx| {
                            state.hooks_confirm = true;
                            cx.notify();
                        });
                    }
                })
        })
        .child(
            div()
                .id("hooks-refresh")
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(0x757d87))
                .hover(|s| s.text_color(rgb(0x9aa2ac)))
                .child("刷新")
                .on_click({
                    let this = this.clone();
                    move |_e: &ClickEvent, _w: &mut Window, app: &mut App| {
                        this.update(app, |state: &mut AppState, cx| {
                            state.refresh_hooks(cx);
                            cx.notify();
                        });
                    }
                }),
        );
    col = col.child(if busy {
        div().text_xs().text_color(rgb(0x757d87)).child("处理中…")
    } else {
        actions
    });
    col
}
