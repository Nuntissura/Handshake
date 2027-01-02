//! Giving every part of the app its way to the backend, and taking it back with the account.

use super::*;

impl HandshakeApp {
    pub(super) fn refresh_mcp_durability_binding(&mut self, base_url: &str) {
        self.mcp_durability_generation = self.mcp_durability_generation.wrapping_add(1);
        if !self.workspace_is_open() {
            self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).clear_workspace_activation_readback();
            *self.mcp_durability.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        let binding = self.diagnostic_provenance.as_ref().zip(self.local_account.context())
            .filter(|(_, account)| account.is_active())
            .map(|(provenance, account)| crate::mcp::server::ArgusDurabilityBinding {
                generation: self.mcp_durability_generation,
                diagnostics_session_id: provenance.session_id(),
                client: crate::backend_client::ArgusActionReceiptClient::new(base_url)
                    .with_authenticated_context(Some(account.clone()))
                    .with_workspace_id(&self.active_project_id),
                signing_secret: provenance.argus_signing_secret_provider(),
            });
        *self.mcp_durability.lock().unwrap_or_else(|e| e.into_inner()) = binding;
    }

    pub(super) fn bind_backend_clients(&mut self, base_url: &str, handle: tokio::runtime::Handle) {
        self.factories.insert(
            PaneType::ModelRuntime,
            Box::new(crate::model_runtime_panel::ModelRuntimePaneFactory::with_transport(
                Arc::new(
                    crate::backend_client::ModelRuntimeRegistryClient::new(base_url, handle.clone())
                        .with_authenticated_context(self.local_account.context().cloned()),
                ),
            )),
        );
        self.factories.insert(
            PaneType::Wp1OrchestrationConsole,
            Box::new(crate::console_stream_pane::ConsoleStreamPaneFactory::with_transport(
                Arc::new(
                    crate::backend_client::ConsoleStreamClient::new(base_url, handle.clone())
                        .with_authenticated_context(self.local_account.context().cloned()),
                ),
            )),
        );
        self.waiting_items = crate::waiting_items::WaitingItems::new(
            base_url, handle.clone(), self.local_account.context().cloned(),
        );
        let operator_chat_client = Arc::new(
            crate::backend_client::OperatorChatClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
        );
        if let Ok(mut chat) = self.runtime_chat_panel.lock() {
            let client = crate::runtime_chat::RuntimeChatClient::new(base_url, handle.clone());
            if self.local_account.context().is_some() {
                chat.rebind_client(client.with_operator_chat(operator_chat_client.clone()));
            } else if chat.is_connected() {
                chat.rebind_client(client);
            }
        }
        let operator_chat = crate::operator_chat_pane::OperatorChatLaunchPaneFactory::with_client(
            operator_chat_client,
        ).with_waiting_list(Arc::new(self.waiting_items.clone()));
        self.operator_chat_inventory_refresh = self.local_account.context()
            .and_then(|account| operator_chat.inventory_refresh_handle(account.clone()));
        self.factories.insert(PaneType::OperatorChatLaunch, Box::new(operator_chat));
        self.factories.insert(PaneType::Jobs, Box::new(self.waiting_items.clone()));
        self.workspaces.opening.close();
        self.refresh_mcp_durability_binding(base_url);
        self.session_limit.acts.extend([SessionLimitAct::Forget, SessionLimitAct::Follow]);
        self.factories.insert(PaneType::SwarmLaneDiagnostics, Box::new(
            crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsPaneFactory::with_transport(Arc::new(
                crate::backend_client::SwarmLaneDiagnosticsClient::new(base_url, handle.clone())
                    .with_authenticated_context(self.local_account.context().cloned()),
            )),
        ));
        self.reset_cloud_access();
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        self.quick_switcher.forget();
        // MT-156: /atelier/* requires the account session.
        self.rebind_atelier_client(Some(
            crate::backend_client::AtelierClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
        ));
        // MT-028 remediation: the mounted Loom Search factory owns its transport client just like
        // Find-in-Files. Rebind the concrete factory too, otherwise a managed-runtime proof (and any
        // future explicit backend adapter) changes the app clients while Loom Search silently keeps
        // calling the production default URL.
        self.factories.insert(
            PaneType::LoomSearchV2,
            Box::new(crate::loom_search_v2::LoomSearchV2PaneFactory::new(
                crate::backend_client::LoomSearchV2Client::new(base_url, handle.clone())
                    .with_authenticated_context(self.local_account.context().cloned()),
                Arc::clone(&self.loom_search_v2_shared),
            )),
        );
        // MT-029: the mounted Find-in-Files factory owns its clients, so rebinding the app test backend
        // must replace that concrete factory too. Otherwise a production-mounted integration proof still
        // talks to the hard-coded production URL while every other app client uses the managed backend.
        let find_in_files_factory = crate::find_in_files::FindInFilesPaneFactory::new(
            crate::backend_client::WorkspaceSearchClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
            crate::backend_client::RichDocClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
            Arc::clone(&self.find_in_files_shared),
        );
        self.find_in_files_state = find_in_files_factory.states_handle();
        self.shared_find = Default::default();
        self.factories
            .insert(PaneType::FindInFiles, Box::new(find_in_files_factory));
        // MT-034/MT-065: Quick Switcher search and the follow-up code-symbol resolver are one
        // production navigation path. Keep both clients on the same explicitly bound backend;
        // otherwise a managed-runtime search can return an entity from `base_url` and Enter can
        // silently point-get that same id from the production default instead.
        let client = CodeNavClient::new(base_url)
            .with_authenticated_context(self.local_account.context().cloned());
        self.editor_mounts.code_documents.install_code_nav_client(client.clone());
        self.code_opening.client = client;
        self.rich_doc_base_url = base_url.to_owned();
        if let Ok(mut session) = self.editor_mounts.session.lock() {
            session.backend_base_url = base_url.to_owned();
        }
        for rich_state in self.editor_mounts.rich_documents.states() {
            rich_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .rebind_backend(base_url);
        }
        if let Ok(mut slot) = self.rich_doc_load_cell.lock() {
            slot.clear();
        }
        let _ = self.note_loads.update(self.frame_counter, NoteEvent::Rebind);
        self.pending_note_references.clear();
        self.left_rail
            .project_tree
            .bind_authenticated_context(self.local_account.context().cloned());
        self.left_rail
            .project_tree
            .load_from_backend(base_url, &handle);
        self.runtime_handle = Some(handle);
    }

    pub(super) fn reset_account_workspace(&mut self, ctx: &egui::Context) {
        self.workspaces.editor = None;
        self.finish_unsaved_code();
        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).retire_capture_context();
        self.rebind_atelier_client(None);
        {
            let windows = self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for pane_id in self.popout_argus_epochs.keys() {
                windows.unregister(&crate::popout_window::argus_window_id(pane_id));
            }
        }
        crate::settings_dialog::clear_cloud_key_state(ctx, &mut self.cloud.state);
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        for task in self.layout.tasks.drain(..) {
            task.abort();
        }
        if let Some(task) = self.backend.task.take() {
            task.abort();
        }
        for task in self.settings.tasks.drain(..) {
            task.abort();
        }
        if let Some(host) = self.language_host.as_mut() {
            host.shutdown();
        }
        let Some(rt) = self.rt.take() else {
            return;
        };
        let mut fresh = Self::fresh_production_shell(
            rt,
            self.diag_session.take(),
            self.gpu_info.clone(),
            &self.rich_doc_base_url,
        );
        fresh.local_account = std::mem::take(&mut self.local_account);
        // Every request belongs to an account that has just ended.
        fresh.workspaces = workspaces::WorkspaceHost::following(std::mem::take(&mut self.workspaces));
        fresh.account_has_private_state = fresh.local_account.context().is_some();
        fresh.mcp_server = self.mcp_server.take();
        fresh.mcp_durability = self.mcp_durability.clone();
        fresh.mcp_durability_generation = self.mcp_durability_generation;
        fresh.mcp_token = self.mcp_token.clone();
        fresh.mcp_snapshot = self.mcp_snapshot.clone();
        fresh.mcp_windows = self.mcp_windows.clone();
        fresh.mcp_action_channel = self.mcp_action_channel.clone();
        fresh.palmistry = self.palmistry.take();
        fresh.diagnostic_provenance = self.diagnostic_provenance.take();
        if let Some(provenance) = &fresh.diagnostic_provenance {
            provenance.invalidate();
        }
        fresh.frame_counter = self.frame_counter;
        fresh.heartbeat_clock = self.heartbeat_clock;
        fresh.current_theme = self.current_theme;
        fresh.native_editor_participant_actor_id = self.native_editor_participant_actor_id.clone();
        fresh.frame_ctx = Some(ctx.clone());
        if let Ok(mut snapshot) = fresh.mcp_snapshot.lock() {
            *snapshot = empty_snapshot();
        }
        if let Ok(mut channel) = fresh.mcp_action_channel.lock() {
            channel.reject_queued_for_operator_input();
        }
        for motion_ctx in [
            Some(ctx),
            self.frame_ctx.as_ref(),
            self.settings_detached_context.as_ref(),
            self.settings_effect_context.as_ref(),
        ].into_iter().flatten() {
            motion_preference::apply_motion_preference(motion_ctx, MotionPreference::Normal);
        }
        let waiting = crate::event_emitter::waiting_frame_events(ctx)
            + crate::interop::InteractionBus::get_or_init(ctx).lock().unwrap_or_else(|e| e.into_inner()).waiting_events();
        ctx.data_mut(|data| data.clear());
        crate::interop::InteractionBus::get_or_init(ctx).lock().unwrap_or_else(|e| e.into_inner()).report_dropped_events(waiting);
        let base = self.rich_doc_base_url.clone();
        let handle = fresh.runtime().handle().clone();
        fresh.bind_backend_clients(&base, handle.clone());
        let account = fresh.local_account.context().cloned();
        fresh.layout = layout_saving::LayoutHost::new(LayoutBackend::new(&base, LAYOUT_SCHEMA_ID, account.clone()));
        fresh.settings = settings_saving::SettingsHost::new(SettingsBackend::new(&base, account));
        if fresh.local_account.context().is_some() {
            fresh.refetch_workspaces();
        }
        *self = fresh;
    }
}
