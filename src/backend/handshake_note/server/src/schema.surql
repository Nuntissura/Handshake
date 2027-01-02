-- The text of notes (MT-284). No login reads or writes these tables itself: the routes check the right to the workspace
-- and then work as the system, because the log has to stay whole.

-- A note: where its log ends. Its id is the id of the note.
DEFINE TABLE OVERWRITE note_heads SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE workspace ON TABLE note_heads TYPE string READONLY;
DEFINE FIELD OVERWRITE folder ON TABLE note_heads TYPE string;
DEFINE FIELD OVERWRITE title ON TABLE note_heads TYPE string;
-- The title in small letters, as links name it.
DEFINE FIELD OVERWRITE name ON TABLE note_heads TYPE string;
DEFINE FIELD OVERWRITE number ON TABLE note_heads TYPE int;
DEFINE FIELD OVERWRITE hash ON TABLE note_heads TYPE string;
-- Since when it is deleted. Whoever reads the tables below for a list leaves deleted notes out.
DEFINE FIELD OVERWRITE deleted_at ON TABLE note_heads TYPE option<int>;
-- The paths that it had before, the newest last. A link that could not be changed still finds it by them.
DEFINE FIELD OVERWRITE former ON TABLE note_heads TYPE array<string> DEFAULT [];
DEFINE INDEX OVERWRITE note_heads_name ON TABLE note_heads FIELDS workspace, name;

-- Folders, so that one without notes stays. The id is [workspace, path in small letters].
DEFINE TABLE OVERWRITE note_folders SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE workspace ON TABLE note_folders TYPE string READONLY;
DEFINE FIELD OVERWRITE path ON TABLE note_folders TYPE string;

-- Every change of a note, only ever added. Its id is [note, number]. Each hash covers the one before it.
DEFINE TABLE OVERWRITE note_log SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE note ON TABLE note_log TYPE string READONLY;
DEFINE FIELD OVERWRITE number ON TABLE note_log TYPE int READONLY;
DEFINE FIELD OVERWRITE at ON TABLE note_log TYPE int READONLY;
DEFINE FIELD OVERWRITE author_kind ON TABLE note_log TYPE 'person' | 'model' READONLY;
DEFINE FIELD OVERWRITE author ON TABLE note_log TYPE string READONLY;
DEFINE FIELD OVERWRITE accepted_by ON TABLE note_log TYPE option<string> READONLY;
DEFINE FIELD OVERWRITE kind ON TABLE note_log TYPE 'start' | 'change' | 'undo' | 'redo' | 'action' READONLY;
DEFINE FIELD OVERWRITE what ON TABLE note_log TYPE string READONLY;
DEFINE FIELD OVERWRITE continues ON TABLE note_log TYPE bool READONLY;
DEFINE FIELD OVERWRITE action ON TABLE note_log TYPE option<string> READONLY;
-- "person:" or "model:" and the id.
DEFINE FIELD OVERWRITE login ON TABLE note_log TYPE string READONLY;
DEFINE FIELD OVERWRITE window ON TABLE note_log TYPE int READONLY;
DEFINE FIELD OVERWRITE request ON TABLE note_log TYPE int READONLY;
DEFINE FIELD OVERWRITE delta ON TABLE note_log TYPE bytes READONLY;
DEFINE FIELD OVERWRITE changes ON TABLE note_log TYPE string READONLY;
DEFINE FIELD OVERWRITE previous ON TABLE note_log TYPE string READONLY;
DEFINE FIELD OVERWRITE hash ON TABLE note_log TYPE string READONLY;
DEFINE INDEX OVERWRITE note_log_action ON TABLE note_log FIELDS action;

-- The exact text after an entry of the log, so that a note opens without reading all of it. Its id is [note, number].
DEFINE TABLE OVERWRITE note_snapshots SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE note ON TABLE note_snapshots TYPE string READONLY;
DEFINE FIELD OVERWRITE number ON TABLE note_snapshots TYPE int READONLY;
DEFINE FIELD OVERWRITE text ON TABLE note_snapshots TYPE string READONLY;
DEFINE FIELD OVERWRITE state ON TABLE note_snapshots TYPE bytes READONLY;

-- One action over several notes. Its entries name it.
DEFINE TABLE OVERWRITE note_actions SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE workspace ON TABLE note_actions TYPE string READONLY;
DEFINE FIELD OVERWRITE at ON TABLE note_actions TYPE int READONLY;
DEFINE FIELD OVERWRITE author_kind ON TABLE note_actions TYPE 'person' | 'model' READONLY;
DEFINE FIELD OVERWRITE author ON TABLE note_actions TYPE string READONLY;
DEFINE FIELD OVERWRITE what ON TABLE note_actions TYPE string READONLY;
-- As JSON: the notes with their place before and after it, and the folders that came and went.
DEFINE FIELD OVERWRITE arranged ON TABLE note_actions TYPE string READONLY;
DEFINE FIELD OVERWRITE takes_back ON TABLE note_actions TYPE option<string> READONLY;

-- From here on everything follows from the texts and can be built again. The ids come from the content.
-- Up to which entry the rows of a note are right. Its id is the id of the note.
DEFINE TABLE OVERWRITE note_indexed SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE number ON TABLE note_indexed TYPE int;

DEFINE ANALYZER OVERWRITE note_words TOKENIZERS class FILTERS lowercase;
DEFINE TABLE OVERWRITE note_parts SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE workspace ON TABLE note_parts TYPE string;
DEFINE FIELD OVERWRITE note ON TABLE note_parts TYPE string;
DEFINE FIELD OVERWRITE key ON TABLE note_parts TYPE string;
DEFINE FIELD OVERWRITE target ON TABLE note_parts TYPE string;
DEFINE FIELD OVERWRITE text ON TABLE note_parts TYPE string;
DEFINE FIELD OVERWRITE count ON TABLE note_parts TYPE int;
DEFINE INDEX OVERWRITE note_parts_text ON TABLE note_parts FIELDS text FULLTEXT ANALYZER note_words BM25;

DEFINE TABLE OVERWRITE note_links SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE workspace ON TABLE note_links TYPE string;
DEFINE FIELD OVERWRITE note ON TABLE note_links TYPE string;
DEFINE FIELD OVERWRITE key ON TABLE note_links TYPE string;
DEFINE FIELD OVERWRITE target ON TABLE note_links TYPE string;
DEFINE FIELD OVERWRITE text ON TABLE note_links TYPE string;
DEFINE FIELD OVERWRITE count ON TABLE note_links TYPE int;
DEFINE INDEX OVERWRITE note_links_target ON TABLE note_links FIELDS workspace, target;

DEFINE TABLE OVERWRITE note_tags SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE workspace ON TABLE note_tags TYPE string;
DEFINE FIELD OVERWRITE note ON TABLE note_tags TYPE string;
DEFINE FIELD OVERWRITE key ON TABLE note_tags TYPE string;
DEFINE FIELD OVERWRITE target ON TABLE note_tags TYPE string;
DEFINE FIELD OVERWRITE text ON TABLE note_tags TYPE string;
DEFINE FIELD OVERWRITE count ON TABLE note_tags TYPE int;
DEFINE INDEX OVERWRITE note_tags_target ON TABLE note_tags FIELDS workspace, target;

-- Properties, headings (h1 to h6) and the names of blocks (^name).
DEFINE TABLE OVERWRITE note_properties SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE workspace ON TABLE note_properties TYPE string;
DEFINE FIELD OVERWRITE note ON TABLE note_properties TYPE string;
DEFINE FIELD OVERWRITE key ON TABLE note_properties TYPE string;
DEFINE FIELD OVERWRITE target ON TABLE note_properties TYPE string;
DEFINE FIELD OVERWRITE text ON TABLE note_properties TYPE string;
DEFINE FIELD OVERWRITE count ON TABLE note_properties TYPE int;
DEFINE INDEX OVERWRITE note_properties_target ON TABLE note_properties FIELDS workspace, target;
