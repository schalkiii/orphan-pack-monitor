use super::*;

impl AppState {
    /// 初始加载态：窗口立即可见，审计在后台线程进行（冷启动不阻塞 UI）。
    pub(super) fn loading(
        settings: capture_host::GuiSettings,
        capture_status: capture_host::CaptureStatus,
        tray_rx: Option<Receiver<tray::TrayCommand>>,
    ) -> Self {
        Self {
            results: Vec::new(),
            summary: Summary::default(),
            rows: Vec::new(),
            selected: None,
            verdict_filter: None,
            manager_filter: None,
            row_filter: RowFilter::default(),
            view_counts: ViewCounts::default(),
            sort_key: SortKey::Verdict,
            sort_dir: SortDir::Asc,
            status_line: "".into(),
            warnings: Vec::new(),
            loading: true,
            etw_on: false,
            settings,
            capture_on: capture_status.is_on(),
            capture_status,
            tray_rx,
            since_days: 30,
            ignored: Vec::new(),
            detected_envs: Vec::new(),
            removal_selected: HashSet::new(),
            removal_confirm: false,
            removal_status: None,
            removal_pending: Vec::new(),
            removing: false,
            audit_generation: 0,
            orphan_shims: Vec::new(),
            shim_confirm: false,
            shim_removing: false,
            shim_pending: false,
            shim_status: None,
            right_panel: RightPanel::Evidence,
            snapshots: Vec::new(),
            drift_old: None,
            drift_new: None,
            drift_result: None,
            drift_busy: false,
            hooks_status: None,
            hooks_busy: false,
            hooks_confirm: false,
            hooks_feedback: None,
        }
    }

    /// 后台审计完成后回填状态（成功与失败路径共用）。
    /// 错误已在 spawn 侧格式化为字符串（gui 不直接依赖 anyhow）。
    /// 档位/管理器筛选与排序跨审计保留：用户盯着「npm + 未用」重跑审计，多半还想看同一视图。
    pub(super) fn apply_report(&mut self, report: Result<orphan_audit_core::AuditReport, String>) {
        self.loading = false;
        match report {
            Ok(report) => {
                self.warnings = report.warnings;
                self.etw_on = report.tracker.available;
                self.detected_envs = report.detected_envs.clone();
                self.summary = Summary::from_results(&report.results);
                self.rows = build_rows(
                    &report.results,
                    self.verdict_filter,
                    self.manager_filter,
                    self.sort_key,
                    self.sort_dir,
                    inventory::npm_default_prefix().as_deref(),
                );
                self.view_counts = ViewCounts::from_rows(&self.rows);
                self.apply_row_filter();
                // 勾选集存的是 results 索引：清单已更新，旧索引指向别的包，
                // 必须整体失效（确认态同步复位——确认的必须是当前所见）
                self.removal_selected.clear();
                self.removal_confirm = false;
                self.shim_confirm = false;
                // 卸载核验（须在 results 被移走之前对照新清单）：
                // 退出码不可信（安全代理吞输出、npm 卸了包也可能报失败），
                // 结论只按重审计后的清单消失与否给出
                if !self.removal_pending.is_empty() {
                    let pending = std::mem::take(&mut self.removal_pending);
                    let (gone, still) = verify_removal(&pending, &report.results);
                    let msg = if still.is_empty() {
                        format!("已移除 {gone} 个包")
                    } else if gone == 0 {
                        format!("未能移除：{}（请到终端手动处理）", still.join("、"))
                    } else {
                        format!(
                            "已移除 {gone} 个包，仍在清单：{}（请到终端手动处理）",
                            still.join("、")
                        )
                    };
                    self.removal_status = Some(msg.into());
                    self.removing = false;
                }
                // 残骸核验：删除动作完成后重审计，残骸清零才算成功
                //（与卸载同一哲学：删除进程的退出码在安全代理环境下不可信）
                if self.shim_pending {
                    self.shim_pending = false;
                    self.shim_removing = false;
                    self.shim_status = Some(if report.orphan_shims.is_empty() {
                        "残骸文件已清理".into()
                    } else {
                        format!(
                            "仍有 {} 组残骸未能删除（文件可能被占用），请到终端手动处理",
                            report.orphan_shims.len()
                        )
                        .into()
                    });
                }
                // 成功后状态行保持安静：包数看图例「全部 N」，ETW 状态看警告横幅
                self.status_line = "".into();
                self.orphan_shims = report.orphan_shims;
                self.results = report.results;
            }
            Err(e) => {
                self.warnings = Vec::new();
                self.detected_envs = Vec::new();
                self.removal_pending.clear();
                self.removing = false;
                // 残骸核验同样依赖重审计成功；失败时撤下悬挂的过程态
                self.shim_pending = false;
                self.shim_removing = false;
                self.shim_status = None;
                // 核验结论依赖重审计成功；失败时悬挂的「正在核验…」必须撤下，
                // 否则操作条永远卡在过程态
                self.removal_status = None;
                self.status_line = format!("审计失败：{e}").into();
            }
        }
    }

    /// 按当前视图档位过滤行（默认根包）：只影响显示，不改变判定与勾选语义。
    pub(super) fn apply_row_filter(&mut self) {
        self.rows.retain(|r| self.row_filter.matches(r));
    }

    pub(super) fn set_row_filter(&mut self, filter: RowFilter, cx: &mut Context<Self>) {
        if self.row_filter == filter {
            return;
        }
        self.row_filter = filter;
        self.selected = None;
        // 勾选集存的是 results 索引，切换可见集后旧索引可能指向不可见行
        self.removal_selected.clear();
        self.removal_confirm = false;
        self.rebuild();
        cx.notify();
    }

    pub(super) fn rebuild(&mut self) {
        self.summary = Summary::from_results(&self.results);
        self.rows = build_rows(
            &self.results,
            self.verdict_filter,
            self.manager_filter,
            self.sort_key,
            self.sort_dir,
            inventory::npm_default_prefix().as_deref(),
        );
        self.view_counts = ViewCounts::from_rows(&self.rows);
        self.apply_row_filter();
        // 保留选中：只要该包仍在当前视图内（未被筛选丢弃）就不清空。
        // selected 是 results 索引，与排序后的行位置无关，按 index 查找判断。
        if let Some(sel) = self.selected {
            if row_by_index(&self.rows, sel).is_none() {
                self.selected = None;
            }
        }
    }

    /// 后台执行审计（启动与「重新审计」/窗口切换/忽略变更共用）：期间置加载态，
    /// 报告回填后由 apply_report 清除。窗口立即响应，不被子进程探测阻塞。
    /// 代次守卫：快速连点时并发审计乱序完成，只有最新代次的报告允许回填。
    pub(super) fn start_audit(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.status_line = "".into();
        self.audit_generation += 1;
        let generation = self.audit_generation;
        let since_days = self.since_days;
        let ignored = self.ignored.clone();
        cx.spawn(async move |this, cx| {
            let report = cx
                .background_executor()
                .spawn(async move {
                    orphan_audit_core::audit(&AuditConfig {
                        since_days,
                        ignore: ignored,
                        ..Default::default()
                    })
                })
                .await;
            let _ = this.update(cx, |state: &mut AppState, cx| {
                if state.audit_generation != generation {
                    return; // 旧请求后完成：丢弃，不得覆盖新报告
                }
                state.apply_report(report.map_err(|e| format!("{e:#}")));
                cx.notify();
            });
        })
        .detach();
    }

    /// 托盘事件轮询：GPUI 没有托盘 API，tray 线程用 channel 投递，这里每 250ms
    /// 取一次；同时每 2 秒刷新采集端存活状态（UAC 取消/采集器崩溃能及时显示）。
    pub(super) fn start_tray_listener(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.tray_rx.take() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let mut last_check = std::time::Instant::now();
            loop {
                while let Ok(cmd) = rx.try_recv() {
                    let _ = this.update(cx, |state, cx| state.handle_tray(cmd, cx));
                }
                if last_check.elapsed() >= Duration::from_secs(2) {
                    last_check = std::time::Instant::now();
                    let status = capture_host::status();
                    let _ = this.update(cx, |state, cx| {
                        if state.capture_status != status {
                            state.capture_status = status;
                            state.capture_on = status.is_on();
                            if status == capture_host::CaptureStatus::Failed {
                                state.status_line =
                                    "ETW 采集未启动：需要管理员权限（UAC 取消或启动失败）".into();
                            }
                            cx.notify();
                        }
                    });
                }
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
            }
        })
        .detach();
    }

    pub(super) fn handle_tray(&mut self, cmd: tray::TrayCommand, cx: &mut Context<Self>) {
        match cmd {
            tray::TrayCommand::Show => {
                capture_host::show_main_window();
                self.status_line = "".into();
            }
            tray::TrayCommand::ToggleCapture => self.toggle_capture(cx),
            tray::TrayCommand::Quit => {
                capture_host::stop();
                QUIT_REQUESTED.store(true, Ordering::Release);
                cx.quit();
            }
        }
    }

    pub(super) fn toggle_capture(&mut self, cx: &mut Context<Self>) {
        if self.capture_on {
            capture_host::stop();
            self.capture_on = false;
            self.capture_status = capture_host::CaptureStatus::Stopped;
            self.settings.capture_enabled = false;
            self.settings.save();
            self.status_line = "ETW 监控已暂停（托盘菜单可恢复）".into();
        } else {
            let status = capture_host::start(self.settings.atime_enabled);
            self.capture_status = status;
            self.capture_on = status.is_on();
            self.settings.capture_enabled = self.capture_on;
            self.settings.save();
            self.status_line = match status {
                capture_host::CaptureStatus::Failed => "ETW 启动失败：请允许管理员权限".into(),
                _ => "ETW 监控已开启".into(),
            };
        }
        cx.notify();
    }

    /// 勾选/取消一行。选择一旦变化，确认态立即复位——确认的必须是当前所见；
    /// 上一轮卸载的反馈也一并清掉（对新选择没有意义，勾选与取消都算选择变化）。
    pub(super) fn toggle_removal(&mut self, idx: usize) {
        if !self.removal_selected.remove(&idx) {
            self.removal_selected.insert(idx);
        }
        self.removal_confirm = false;
        self.removal_status = None;
    }

    /// 执行勾选包的卸载：逐个运行 core `uninstall_command`（与 CLI clean 同源，
    /// 多环境定位一致），经 PowerShell 执行——命令里有 `& "python.exe"` 调用
    /// 运算符与 `Remove-Item`，cmd 不认。完成后重跑审计核验是否真的卸掉。
    /// 不按退出码下结论：安全代理会吞卸载进程的输出、扭曲退出码（实测 npm 卸掉
    /// 了包却报失败），成功与否只看重审计后的清单。
    pub(super) fn remove_selected(&mut self, cx: &mut Context<Self>) {
        let targets: Vec<(String, Option<String>, String)> = self
            .results
            .iter()
            .enumerate()
            .filter(|(i, _)| self.removal_selected.contains(i))
            .filter_map(|(_, r)| {
                orphan_audit_core::actions::uninstall_command(r).map(|cmd| {
                    (
                        r.package.name.clone(),
                        r.package
                            .install_path
                            .as_ref()
                            .map(|p| p.display().to_string()),
                        cmd,
                    )
                })
            })
            .collect();
        let count = targets.len();
        self.removal_confirm = false;
        self.removing = true;
        self.removal_status = Some(format!("正在移除 {count} 个包…").into());
        cx.spawn(async move |this, cx| {
            // 命令串克隆给后台块；targets 本体留给下方核验清单用
            let cmds: Vec<String> = targets.iter().map(|(_, _, c)| c.clone()).collect();
            cx.background_executor()
                .spawn(async move {
                    for cmd in &cmds {
                        let mut command = std::process::Command::new("powershell");
                        command
                            .args(["-NoProfile", "-NonInteractive", "-Command", cmd])
                            .creation_flags(inventory::CREATE_NO_WINDOW);
                        let _ = command.output();
                    }
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                // 全部送去核验：重审计完成后按清单消失与否给结论
                state.removal_pending = targets.into_iter().map(|(n, path, _)| (n, path)).collect();
                state.removal_status = Some("正在重新审计核验…".into());
                // 卸载会改变清单，选中的 results 索引即将失效
                state.removal_selected.clear();
                state.selected = None;
                state.start_audit(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 删除全部卸载残骸：逐个运行 core `shim_removal_commands` 给出的命令（与
    /// clean 脚本的逐文件删除行同源），经 PowerShell 执行；完成后重跑审计核验——
    /// 残骸清零才算成功（同卸载哲学：删除进程的退出码在安全代理环境下不可信）。
    pub(super) fn remove_shims(&mut self, cx: &mut Context<Self>) {
        let cmds = orphan_audit_core::actions::shim_removal_commands(&self.orphan_shims);
        let count = cmds.len();
        self.shim_confirm = false;
        self.shim_removing = true;
        self.shim_status = Some(format!("正在删除 {count} 个残骸文件…").into());
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    for cmd in &cmds {
                        let mut command = std::process::Command::new("powershell");
                        command
                            .args(["-NoProfile", "-NonInteractive", "-Command", cmd])
                            .creation_flags(inventory::CREATE_NO_WINDOW);
                        let _ = command.output();
                    }
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                state.shim_pending = true;
                state.shim_status = Some("正在重新审计核验…".into());
                state.start_audit(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 导出 clean 脚本到桌面（与 CLI `clean --output` 同一生成器与写盘函数；
    /// write_script_file 带 UTF-8 BOM，PowerShell 5.1 无 BOM 按 ANSI 读会乱码）。
    pub(super) fn export_script(&mut self, cx: &mut Context<Self>) {
        self.status_line = "正在导出脚本…".into();
        let results = self.results.clone();
        let shims = self.orphan_shims.clone();
        let since_days = self.since_days;
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_executor()
                .spawn(async move {
                    let script =
                        orphan_audit_core::actions::generate_script(&results, &shims, since_days);
                    let path = orphan_audit_core::actions::default_script_export_path();
                    match orphan_audit_core::actions::write_script_file(&path, &script) {
                        Ok(()) => Ok(path),
                        Err(e) => Err(format!("{e}")),
                    }
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                state.status_line = match out {
                    Ok(p) => format!("清理脚本已导出到 {}（审阅后运行）", p.display()).into(),
                    Err(e) => format!("脚本导出失败：{e}").into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// 右栏面板切换（再点同一按钮回到证据链）；首次进入长期对比时加载快照。
    pub(super) fn show_panel(&mut self, panel: RightPanel, cx: &mut Context<Self>) {
        self.right_panel = if self.right_panel == panel {
            RightPanel::Evidence
        } else {
            panel
        };
        if panel == RightPanel::Drift
            && self.right_panel == RightPanel::Drift
            && self.snapshots.is_empty()
        {
            self.load_snapshots(cx);
        }
        cx.notify();
    }

    /// 后台加载月度快照列表（开库不应卡 UI；审计同库写入时可能 busy，错误入结果区）。
    pub(super) fn load_snapshots(&mut self, cx: &mut Context<Self>) {
        if self.drift_busy {
            return;
        }
        self.drift_busy = true;
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    orphan_audit_core::store::Store::open(&orphan_audit_core::default_db_path())
                        .and_then(|st| st.snapshot_ids())
                        .map_err(|e| format!("{e:#}"))
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                state.drift_busy = false;
                match loaded {
                    Ok(ids) => state.snapshots = ids,
                    Err(e) => state.drift_result = Some(Err(e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 执行快照对比（旧 / 新都已选才可点）：库读取与对比都在后台线程。
    pub(super) fn run_drift(&mut self, cx: &mut Context<Self>) {
        let (Some(old), Some(new)) = (self.drift_old.clone(), self.drift_new.clone()) else {
            return;
        };
        self.drift_busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    orphan_audit_core::store::Store::open(&orphan_audit_core::default_db_path())
                        .and_then(|st| st.drift_diff(&old, &new))
                        .map_err(|e| format!("{e:#}"))
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                state.drift_busy = false;
                state.drift_result = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// 钩子面板开关（再点回到证据链）；状态未探测过时后台探测。
    pub(super) fn show_hooks(&mut self, cx: &mut Context<Self>) {
        self.right_panel = if self.right_panel == RightPanel::Hooks {
            RightPanel::Evidence
        } else {
            RightPanel::Hooks
        };
        if self.right_panel == RightPanel::Hooks && self.hooks_status.is_none() && !self.hooks_busy
        {
            self.refresh_hooks(cx);
        }
        cx.notify();
    }

    /// 后台探测钩子状态（python 解释器 / venv / node 逐个查证，要起子进程）。
    pub(super) fn refresh_hooks(&mut self, cx: &mut Context<Self>) {
        self.hooks_busy = true;
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_executor()
                .spawn(async move { hooks::status_info() })
                .await;
            let _ = this.update(cx, |state, cx| {
                state.hooks_busy = false;
                state.hooks_status = Some(status);
                cx.notify();
            });
        })
        .detach();
    }

    /// 安装钩子（一次点击直接执行；装完重新探测，以最新状态为准）。
    pub(super) fn install_hooks(&mut self, cx: &mut Context<Self>) {
        self.hooks_busy = true;
        self.hooks_feedback = Some("正在安装钩子…".into());
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { hooks::install().map_err(|e| format!("{e:#}")) })
                .await;
            let _ = this.update(cx, |state, cx| {
                state.hooks_busy = false;
                state.hooks_feedback = Some(match res {
                    Ok(text) => hooks_feedback_text("钩子已安装，下方为最新状态", &text).into(),
                    Err(e) => format!("钩子安装失败：{e}").into(),
                });
                state.refresh_hooks(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 卸载钩子（两步确认后执行；卸完重新探测）。
    pub(super) fn uninstall_hooks(&mut self, cx: &mut Context<Self>) {
        self.hooks_confirm = false;
        self.hooks_busy = true;
        self.hooks_feedback = Some("正在卸载钩子…".into());
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { hooks::uninstall().map_err(|e| format!("{e:#}")) })
                .await;
            let _ = this.update(cx, |state, cx| {
                state.hooks_busy = false;
                state.hooks_feedback = Some(match res {
                    Ok(text) => hooks_feedback_text("钩子已卸载，下方为最新状态", &text).into(),
                    Err(e) => format!("钩子卸载失败：{e}").into(),
                });
                state.refresh_hooks(cx);
                cx.notify();
            });
        })
        .detach();
    }
}
