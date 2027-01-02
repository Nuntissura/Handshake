//! The Engine Profiles page of the settings. It draws the state and returns what the person wants.

use handshake_app_state_engine_profiles::model_folder::Act as FolderAct;
use handshake_app_state_engine_profiles::{Act, Draft, EngineProfiles, ModelEngine};
use handshake_dexterity::{Device, Engine, ModelFormat, Sampling};

use super::{set_author_id, SettingsOutcome, ENGINE_PROFILE_CREATE_AUTHOR_ID};

pub(super) fn render(ui: &mut egui::Ui, profiles: &mut EngineProfiles) -> SettingsOutcome {
    match page(ui, profiles) {
        Some(act) => SettingsOutcome::EngineProfiles(act),
        None => SettingsOutcome::None,
    }
}

fn page(ui: &mut egui::Ui, profiles: &mut EngineProfiles) -> Option<Act> {
    ui.heading("Engine Profiles");
    if !profiles.is_bound() {
        ui.label("Sign in and open a workspace to manage Engine Profiles.");
        return None;
    }
    if let Some(error) = profiles.error() {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    let free = !profiles.is_busy();
    if !free { ui.label("Saving Engine Profiles..."); }

    let mut wanted = None;
    ui.add_enabled_ui(free, |ui| {
        if button(ui, "settings.engine-profiles.refresh", "Refresh") { wanted = Some(Act::Refresh); }
    });
    wanted = wanted.or(render_model_folder(ui, profiles).map(Act::Folder));

    let Some(registry) = profiles.registry().cloned() else {
        ui.label("Refresh to load the workspace profile registry.");
        return wanted;
    };
    for draft in registry.profiles.iter().filter_map(|stored| Draft::of(&registry, stored)) {
        let Some(snapshot) = &draft.stored else { continue; };
        let profile = &snapshot.profile;
        let prefix = format!("settings.engine-profiles.{}", snapshot.fingerprint);
        ui.separator();
        ui.label(format!(
            "{} · revision {} · {} · {:?} · {:?} · {}",
            profile.id, profile.revision, profile.model.id,
            profile.engine, profile.device, profile.preset.name,
        ));
        let active = registry.active.as_ref() == Some(&snapshot.identity());
        if active { ui.label("Active"); }
        ui.add_enabled_ui(free, |ui| {
            ui.horizontal_wrapped(|ui| {
                if button(ui, &format!("{prefix}.inspect"), "Inspect") {
                    let mut looked_at = draft.clone();
                    looked_at.read_only = true;
                    profiles.edit(Some(looked_at));
                }
                if button(ui, &format!("{prefix}.edit"), "Edit") { profiles.edit(Some(draft.clone())); }
                if button(ui, &format!("{prefix}.delete"), "Delete") { profiles.to_delete = Some(draft.clone()); }
                if !active && button(ui, &format!("{prefix}.activate"), "Make active") {
                    wanted = draft.activate().map(|request| Act::Change { request, ends_draft: false });
                }
            });
        });
    }

    if let Some(draft) = profiles.to_delete.clone() {
        ui.separator();
        ui.label(format!("Delete {} revision {}?", draft.profile.id, draft.profile.revision));
        ui.label("Started runs retain their original profile snapshot.");
        ui.add_enabled_ui(free, |ui| {
            if button(ui, "settings.engine-profiles.delete.confirm", "Confirm delete") {
                wanted = draft.delete().map(|request| Act::Change { request, ends_draft: false });
            }
            if button(ui, "settings.engine-profiles.delete.cancel", "Cancel delete") { profiles.to_delete = None; }
        });
    }

    ui.separator();
    let mut create = false;
    let mut close = false;
    // Everything typed by hand: numbers and digests. Open while a profile is in the editor.
    let advanced = egui::CollapsingHeader::new("Advanced")
        .id_salt("settings.engine-profiles.advanced")
        .open(profiles.draft.is_some().then_some(true))
        .show(ui, |ui| {
            ui.add_enabled_ui(free, |ui| {
                create = button(ui, ENGINE_PROFILE_CREATE_AUTHOR_ID, "Create profile");
            });
            let Some(draft) = profiles.draft.as_mut() else { return; };
            ui.separator();
            ui.add_enabled_ui(free, |ui| {
                render_draft(ui, draft);
                let chat_format = match draft.profile.engine {
                    Engine::BuiltInLlamaCpp => profiles.folder.view.as_ref()
                        .and_then(|view| view.chat_formats.get(&draft.profile.model.content_sha256))
                        .map(String::as_str),
                    Engine::BuiltInCandle => Some("plain text; Candle does not apply a chat template"),
                    _ => None,
                };
                if let Some(chat_format) = chat_format {
                    let line = ui.label(format!("Chat format: {chat_format}"));
                    set_author_id(ui, line.id, "settings.engine-profiles.draft.chat-format");
                }
                ui.add_enabled_ui(!draft.read_only && draft.is_valid(), |ui| {
                    if button(ui, "settings.engine-profiles.draft.save", "Save profile") {
                        wanted = draft.save().map(|request| Act::Change { request, ends_draft: true });
                    }
                });
                if !draft.read_only && !draft.is_valid() { ui.label(draft.problem()); }
            });
            close = button(ui, "settings.engine-profiles.draft.close", "Close editor");
        });
    set_author_id(ui, advanced.header_response.id, "settings.engine-profiles.advanced");
    if close {
        profiles.edit(None);
    } else if create {
        profiles.edit(Some(Draft::new(&registry)));
        crate::mcp::argus::acknowledge_action_effect(ui.ctx(), ENGINE_PROFILE_CREATE_AUTHOR_ID);
    }
    wanted
}

/// The model folder, a preset, a model and Save.
fn render_model_folder(ui: &mut egui::Ui, profiles: &mut EngineProfiles) -> Option<FolderAct> {
    ui.separator();
    ui.strong("New profile from a model file");
    let listed_profiles = profiles.registry().is_some();
    let free = !profiles.is_busy() && !profiles.folder.busy();
    let models = &mut profiles.folder;

    let mut choose = None;
    ui.add_enabled_ui(free, |ui| {
        text(ui, "settings.engine-profiles.folder.path", "Model folder", &mut models.typed);
        ui.horizontal(|ui| {
            if button(ui, "settings.engine-profiles.folder.use", "Use this folder") {
                choose = Some(FolderAct::Choose(models.typed.clone()));
            }
            if button(ui, "settings.engine-profiles.folder.reload", "Look again") {
                choose = Some(FolderAct::LookAgain);
            }
        });
    });
    let Some(view) = models.view.clone() else {
        if let Some(message) = &models.message {
            ui.label(message);
        } else {
            ui.label("Loading the model folder...");
        }
        return choose;
    };
    if let Some(suggestion) = &view.suggestion {
        ui.label(format!("LM Studio keeps its models in {suggestion}"));
        ui.add_enabled_ui(free, |ui| {
            if button(ui, "settings.engine-profiles.folder.suggestion", "Use LM Studio's folder") {
                choose = Some(FolderAct::Choose(suggestion.clone()));
            }
        });
    }
    if let Some(problem) = &view.problem {
        ui.colored_label(ui.visuals().warn_fg_color, problem);
    } else if view.folder.is_none() {
        ui.label("Choose the folder that holds your model files.");
    }

    ui.add_enabled_ui(free, |ui| {
        ui.horizontal(|ui| {
            ui.label("Preset");
            for preset in ModelEngine::ALL {
                let choice = ui.selectable_value(&mut models.engine, preset, preset.name());
                set_author_id(ui, choice.id, &format!("settings.engine-profiles.preset.{}", preset.id().replace('_', "-")));
            }
        });
    });
    let preset = models.engine;
    let preset_problem = view.genie_x_problem.as_ref().filter(|_| preset == ModelEngine::GenieX);
    if let Some(problem) = preset_problem {
        ui.colored_label(ui.visuals().warn_fg_color, problem);
    }

    // The models that the chosen preset opens come first, in the order of the list.
    let (mut listed, closed): (Vec<_>, Vec<_>) = view.models.iter().partition(|model| match preset {
        ModelEngine::Candle => model.candle.is_none(),
        ModelEngine::LlamaCpp => model.llama_cpp.is_none(),
        ModelEngine::GenieX => model.genie_x.is_none(),
    });
    let saveable = preset_problem.is_none()
        && listed.iter().any(|model| models.selected.as_ref() == Some(&model.model));
    listed.extend(closed);
    let mut to_llama_cpp = None;

    // Above the list, so that a long list never pushes it out of the window.
    let mut save = false;
    ui.add_enabled_ui(free && saveable && listed_profiles, |ui| {
        save = button(ui, "settings.engine-profiles.model.save", "Save profile of this model");
    });
    if save {
        if let Some(model) = models.selected.clone() {
            choose = Some(FolderAct::Save { model, engine: preset });
        }
    }
    if let Some((done, total)) = models.progress {
        if total > 0 {
            ui.add(egui::ProgressBar::new(done as f32 / total as f32).text(format!(
                "Reading the model: {:.1} of {:.1} GB", done as f64 / 1e9, total as f64 / 1e9,
            )));
        } else {
            ui.label("Reading the model...");
        }
    }
    if let Some(message) = &models.message {
        ui.label(message);
    }
    egui::ScrollArea::vertical()
        .id_salt("settings.engine-profiles.models")
        .max_height(260.0)
        .show(ui, |ui| {
            for model in listed {
                let (reason, memory) = match preset {
                    ModelEngine::Candle => (&model.candle, &model.candle_memory),
                    ModelEngine::LlamaCpp => (&model.llama_cpp, &model.llama_cpp_memory),
                    ModelEngine::GenieX => (&model.genie_x, &None),
                };
                let opens: Vec<&str> = ModelEngine::ALL.into_iter().filter(|preset| match preset {
                    ModelEngine::Candle => model.candle.is_none(),
                    ModelEngine::LlamaCpp => model.llama_cpp.is_none(),
                    ModelEngine::GenieX => model.genie_x.is_none() && view.genie_x_problem.is_none(),
                }).map(ModelEngine::name).collect();
                let opens = if opens.is_empty() {
                    "no preset opens it".to_owned()
                } else {
                    format!("opens with {}", opens.join(", "))
                };
                let selected = models.selected.as_ref() == Some(&model.model);
                ui.add_enabled_ui(free && reason.is_none() && preset_problem.is_none(), |ui| {
                    let row = ui.selectable_label(selected, &model.name);
                    set_author_id(ui, row.id, &format!("settings.engine-profiles.model.{}", model.model));
                    if row.clicked() { models.selected = Some(model.model.clone()); }
                });
                ui.weak(format!("{}; {opens}", model.detail));
                // The reason that holds for every model is above the list.
                if let Some(reason) = reason.as_ref().filter(|_| preset_problem.is_none()) {
                    ui.weak(reason);
                    if preset == ModelEngine::Candle && model.llama_cpp.is_none() {
                        ui.add_enabled_ui(free, |ui| {
                            let author_id = format!("settings.engine-profiles.model.{}.llama-cpp", model.model);
                            if button(ui, &author_id, "Use llama.cpp") {
                                to_llama_cpp = Some(model.model.clone());
                            }
                        });
                    }
                } else if let Some(memory) = memory {
                    ui.colored_label(ui.visuals().warn_fg_color, memory);
                }
            }
        });

    if to_llama_cpp.is_some() {
        models.engine = ModelEngine::LlamaCpp;
        models.selected = to_llama_cpp;
    }
    choose
}

fn button(
    ui: &mut egui::Ui,
    author_id: &str,
    label: &str,
) -> bool {
    let response = ui.button(label);
    set_author_id(ui, response.id, author_id);
    response.clicked()
}

fn text(
    ui: &mut egui::Ui,
    author_id: &str,
    label: &str,
    value: &mut String,
) {
    ui.label(label);
    let id = ui.make_persistent_id(author_id);
    let mut response = ui.add(egui::TextEdit::singleline(&mut *value).id(id));
    set_author_id(ui, response.id, author_id);
    crate::mcp::accesskit_text_field(ui, &mut response, value);
}

fn whole_number(
    ui: &mut egui::Ui,
    author_id: &str,
    label: &str,
    value: &mut u32,
) {
    ui.label(label);
    let response = ui.add(egui::DragValue::new(value));
    set_author_id(ui, response.id, author_id);
}

fn number(
    ui: &mut egui::Ui,
    author_id: &str,
    label: &str,
    value: &mut f64,
) {
    ui.label(label);
    let response = ui.add(egui::DragValue::new(value).speed(0.01));
    set_author_id(ui, response.id, author_id);
}

fn render_draft(ui: &mut egui::Ui, draft: &mut Draft) {
    ui.add_enabled_ui(!draft.read_only, |ui| {
        ui.add_enabled_ui(draft.stored.is_none(), |ui| {
            text(
                ui, "settings.engine-profiles.draft.id", "Profile ID",
                &mut draft.profile.id,
            );
        });
        text(
            ui, "settings.engine-profiles.draft.model", "Registered model ID",
            &mut draft.profile.model.id,
        );
        text(
            ui, "settings.engine-profiles.draft.digest", "Model artifact SHA-256",
            &mut draft.profile.model.content_sha256,
        );
        text(
            ui, "settings.engine-profiles.draft.preset", "Preset name",
            &mut draft.profile.preset.name,
        );

        ui.label(format!("Revision: {}", draft.profile.revision));

        ui.horizontal(|ui| {
            ui.label("Engine");
            let qairt = ui.selectable_value(
                &mut draft.profile.engine, Engine::GenieXQairt, "GenieX QAIRT",
            );
            set_author_id(ui, qairt.id, "settings.engine-profiles.draft.engine.qairt");
            let llama = ui.selectable_value(
                &mut draft.profile.engine, Engine::GenieXLlamaCpp, "GenieX llama_cpp",
            );
            set_author_id(ui, llama.id, "settings.engine-profiles.draft.engine.llama-cpp");
            // An engine inside the backend runs on the CPU only, so its other choices follow from it.
            for (engine, name, author, format, sampling) in [
                (Engine::BuiltInCandle, "Built-in Candle", "settings.engine-profiles.draft.engine.built-in-candle",
                    ModelFormat::Safetensors, built_in_candle_sampling()),
                (Engine::BuiltInLlamaCpp, "Built-in llama.cpp",
                    "settings.engine-profiles.draft.engine.built-in-llama-cpp",
                    ModelFormat::Gguf, built_in_llama_cpp_sampling()),
            ] {
                let choice = ui.selectable_value(&mut draft.profile.engine, engine, name);
                set_author_id(ui, choice.id, author);
                if choice.changed() {
                    draft.profile.device = Device::Cpu;
                    draft.profile.model.format = format;
                    draft.profile.model.compiled_context.get_or_insert(0);
                    draft.profile.preset.sampling = sampling;
                }
            }
        });

        ui.horizontal(|ui| {
            ui.label("Device");
            let cpu = ui.selectable_value(
                &mut draft.profile.device, Device::Cpu, "CPU",
            );
            set_author_id(ui, cpu.id, "settings.engine-profiles.draft.device.cpu");
            let npu = ui.selectable_value(
                &mut draft.profile.device, Device::Npu, "NPU",
            );
            set_author_id(ui, npu.id, "settings.engine-profiles.draft.device.npu");
        });

        ui.horizontal(|ui| {
            ui.label("Artifact format");
            let qairt = ui.selectable_value(
                &mut draft.profile.model.format,
                ModelFormat::QairtW4a16,
                "QAIRT W4A16",
            );
            set_author_id(ui, qairt.id, "settings.engine-profiles.draft.format.qairt");
            let gguf = ui.selectable_value(
                &mut draft.profile.model.format,
                ModelFormat::GgufQ4_0,
                "GGUF Q4_0",
            );
            set_author_id(ui, gguf.id, "settings.engine-profiles.draft.format.gguf");
            for (format, name, author) in [
                (ModelFormat::Safetensors, "Safetensors", "settings.engine-profiles.draft.format.safetensors"),
                (ModelFormat::Gguf, "GGUF (any)", "settings.engine-profiles.draft.format.gguf-any"),
            ] {
                let choice = ui.selectable_value(&mut draft.profile.model.format, format, name);
                set_author_id(ui, choice.id, author);
            }
        });

        let mut compiled = draft.profile.model.compiled_context.is_some();
        let (known, length) = if draft.profile.engine.is_built_in() {
            ("The model states its context length", "Context length of the model")
        } else {
            ("Compiled context limit", "Compiled context")
        };
        let response = ui.checkbox(&mut compiled, known);
        set_author_id(ui, response.id, "settings.engine-profiles.draft.compiled-context.enabled");
        if response.changed() {
            draft.profile.model.compiled_context = compiled.then_some(0);
        }
        if let Some(limit) = &mut draft.profile.model.compiled_context {
            whole_number(
                ui, "settings.engine-profiles.draft.compiled-context",
                length, limit,
            );
        }

        whole_number(
            ui, "settings.engine-profiles.draft.context",
            "Context limit", &mut draft.profile.preset.context_limit,
        );
        whole_number(
            ui, "settings.engine-profiles.draft.max-tokens",
            "Maximum generated tokens", &mut draft.profile.preset.max_tokens,
        );

        ui.horizontal(|ui| {
            let is_qairt = matches!(
                draft.profile.preset.sampling, Sampling::Qairt { .. }
            );
            if button(
                ui, "settings.engine-profiles.draft.sampling.qairt", "QAIRT sampling",
            ) && !is_qairt {
                draft.profile.preset.sampling =
                    Sampling::Qairt { temperature: 0.0, seed: 0 };
            }
            if button(
                ui, "settings.engine-profiles.draft.sampling.llama-cpp",
                "llama_cpp sampling",
            ) && !matches!(draft.profile.preset.sampling, Sampling::LlamaCpp { .. }) {
                draft.profile.preset.sampling = Sampling::LlamaCpp {
                    temperature: 0.0, top_k: 0, top_p: 0.0, min_p: 0.0,
                };
            }
            if button(
                ui, "settings.engine-profiles.draft.sampling.built-in-candle", "Built-in Candle sampling",
            ) && !matches!(draft.profile.preset.sampling, Sampling::BuiltInCandle { .. }) {
                draft.profile.preset.sampling = built_in_candle_sampling();
            }
            if button(
                ui, "settings.engine-profiles.draft.sampling.built-in-llama-cpp", "Built-in llama.cpp sampling",
            ) && !matches!(draft.profile.preset.sampling, Sampling::BuiltInLlamaCpp { .. }) {
                draft.profile.preset.sampling = built_in_llama_cpp_sampling();
            }
        });

        match &mut draft.profile.preset.sampling {
            Sampling::Qairt { temperature, seed } => {
                number(
                    ui, "settings.engine-profiles.draft.temperature",
                    "Temperature", temperature,
                );
                ui.label("Seed");
                let response = ui.add(egui::DragValue::new(seed));
                set_author_id(ui, response.id, "settings.engine-profiles.draft.seed");
            }
            Sampling::LlamaCpp { temperature, top_k, top_p, min_p } => {
                number(
                    ui, "settings.engine-profiles.draft.temperature",
                    "Temperature", temperature,
                );
                whole_number(
                    ui, "settings.engine-profiles.draft.top-k", "Top K", top_k,
                );
                number(
                    ui, "settings.engine-profiles.draft.top-p", "Top P", top_p,
                );
                number(
                    ui, "settings.engine-profiles.draft.min-p", "Min P", min_p,
                );
            }
            Sampling::BuiltInCandle { temperature, top_k, top_p, seed } =>
                built_in_sampling_fields(ui, temperature, top_k, top_p, None, seed),
            Sampling::BuiltInLlamaCpp { temperature, top_k, top_p, min_p, seed } =>
                built_in_sampling_fields(ui, temperature, top_k, top_p, Some(min_p), seed),
        }
    });
}

fn built_in_candle_sampling() -> Sampling {
    Sampling::BuiltInCandle { temperature: 0.7, top_k: 40, top_p: 0.95, seed: 0 }
}

fn built_in_llama_cpp_sampling() -> Sampling {
    Sampling::BuiltInLlamaCpp { temperature: 0.7, top_k: 40, top_p: 0.95, min_p: 0.05, seed: 0 }
}

fn built_in_sampling_fields(
    ui: &mut egui::Ui,
    temperature: &mut f64,
    top_k: &mut u32,
    top_p: &mut f64,
    min_p: Option<&mut f64>,
    seed: &mut u32,
) {
    number(ui, "settings.engine-profiles.draft.temperature", "Temperature", temperature);
    whole_number(ui, "settings.engine-profiles.draft.top-k", "Top K (0 is no limit)", top_k);
    number(ui, "settings.engine-profiles.draft.top-p", "Top P (1 is no limit)", top_p);
    if let Some(min_p) = min_p {
        number(ui, "settings.engine-profiles.draft.min-p", "Min P (0 is no limit)", min_p);
    }
    whole_number(ui, "settings.engine-profiles.draft.seed", "Seed", seed);
}
