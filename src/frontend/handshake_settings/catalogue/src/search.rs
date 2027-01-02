//! For the search in files: `handshake_code_editor_folder_search` and `handshake_code_search`.

use std::time::Duration;

use handshake_code_editor_folder_search::{Choices, Order, Walk, MAX_PLACES};
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

const ORDERS: [(&str, &str); 6] = [
    ("default", "By folder and name"),
    ("fileNames", "By name, whatever the folder"),
    ("type", "By the ending of the name"),
    ("modified", "The file that was changed last first"),
    ("countDescending", "Most places first"),
    ("countAscending", "Fewest places first"),
];

pub fn settings() -> Vec<Setting> {
    let start = Choices::default();
    const WALK: &str = "handshake_code_editor_folder_search: Scope::walk";
    const VIEW: &str = "handshake_code_search: SearchRules::choices";
    let new = |key, kind, start, name, explanation, read_by| {
        Setting::new(key, Place::Search, kind, start, name, explanation, read_by)
    };
    vec![
        new(
            "search.searchOnType",
            Kind::OnOff,
            json!(start.on_type.is_some()),
            "Search while typing",
            "The search in files begins by itself. Without this it begins with Enter or the button.",
            VIEW,
        ),
        new(
            "search.searchOnTypeDebouncePeriod",
            Kind::Whole { least: 0, most: 10_000 },
            json!(300),
            "Pause before it searches",
            "In thousandths of a second after the last letter, when it searches while typing.",
            VIEW,
        )
        .advanced()
        .other_words("debounce delay"),
        new(
            "search.smartCase",
            Kind::OnOff,
            json!(start.smart_case),
            "A capital makes capitals count",
            "Words in small letters find all; with a capital in them only the same letters are found.",
            VIEW,
        )
        .other_words("smart case sensitive"),
        new(
            "search.sortOrder",
            Kind::Choice(&ORDERS),
            json!("default"),
            "Order of the files that were found",
            "In the search in files.",
            VIEW,
        )
        .other_words("sort"),
        new(
            "search.showLineNumbers",
            Kind::OnOff,
            json!(start.line_numbers),
            "Line numbers in the results",
            "The number of its line stands before each place.",
            VIEW,
        ),
        new(
            "search.searchEditor.defaultNumberOfContextLines",
            Kind::Whole { least: 0, most: 50 },
            json!(start.context),
            "Lines around each place in a tab",
            "When the results of a search are opened in a tab. The search itself has a field for another number.",
            VIEW,
        )
        .other_words("context search editor"),
        new(
            "search.quickAccess.preserveInput",
            Kind::OnOff,
            json!(start.keeps_quick),
            "Keep the words of the quick search",
            "The quick search opens with what was typed the last time.",
            VIEW,
        ),
        new(
            "search.maxResults",
            Kind::or_nothing(Kind::Whole { least: 1, most: 10_000_000 }),
            json!(MAX_PLACES),
            "Most places in one search",
            "The search ends there and says that there are more. Without a number it goes on; that can need much memory.",
            "handshake_code_editor_folder_search: Scope::most",
        ),
        new(
            "search.useIgnoreFiles",
            Kind::OnOff,
            json!(start.walk.ignore_files),
            "Leave out what Git leaves out",
            "What the .gitignore and .ignore files in the folder name is not searched.",
            WALK,
        )
        .other_words("gitignore exclude"),
        new(
            "search.useParentIgnoreFiles",
            Kind::OnOff,
            json!(start.walk.ignore_files_above),
            "Also the .gitignore files above the folder",
            "Counts when a search leaves out what Git leaves out.",
            WALK,
        )
        .advanced(),
        new(
            "search.useGlobalIgnoreFiles",
            Kind::OnOff,
            json!(start.walk.global_ignore_file),
            "Also the list that Git has for all folders",
            "Counts when a search leaves out what Git leaves out.",
            WALK,
        )
        .advanced()
        .other_words("global gitignore excludesfile"),
        new(
            "search.followSymlinks",
            Kind::OnOff,
            json!(start.walk.linked_folders),
            "Search in folders that are links",
            "Files that are links themselves are not searched.",
            WALK,
        )
        .other_words("follow symbolic symlinks"),
        new(
            "search.ripgrep.maxThreads",
            Kind::Whole { least: 0, most: 64 },
            json!(start.walk.threads),
            "Files searched at the same time",
            "0 takes what fits this computer. A small number leaves more of it for other work.",
            WALK,
        )
        .advanced()
        .other_words("threads"),
    ]
}

pub fn choices(settings: &Settings) -> Result<Choices, String> {
    let is_on = |key| settings.get::<bool>(key, None);
    let on_type = if is_on("search.searchOnType")? {
        Some(Duration::from_millis(settings.get("search.searchOnTypeDebouncePeriod", None)?))
    } else {
        None
    };
    Ok(Choices {
        walk: Walk {
            ignore_files: is_on("search.useIgnoreFiles")?,
            ignore_files_above: is_on("search.useParentIgnoreFiles")?,
            global_ignore_file: is_on("search.useGlobalIgnoreFiles")?,
            linked_folders: is_on("search.followSymlinks")?,
            threads: settings.get("search.ripgrep.maxThreads", None)?,
        },
        most: settings.get::<Option<usize>>("search.maxResults", None)?.unwrap_or(usize::MAX),
        smart_case: is_on("search.smartCase")?,
        order: match settings.get::<String>("search.sortOrder", None)?.as_str() {
            "fileNames" => Order::Name,
            "type" => Order::Ending,
            "modified" => Order::Changed,
            "countDescending" => Order::MostFirst,
            "countAscending" => Order::FewestFirst,
            _ => Order::Path,
        },
        on_type,
        line_numbers: is_on("search.showLineNumbers")?,
        context: settings.get("search.searchEditor.defaultNumberOfContextLines", None)?,
        keeps_quick: is_on("search.quickAccess.preserveInput")?,
    })
}
