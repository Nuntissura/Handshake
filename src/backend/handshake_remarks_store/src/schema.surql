-- Remarks on lines of files and notes (MT-299). They belong to a workspace: who may read it sees them. The functions
-- fn::mt109_has_workspace_access and the tables workspaces and principals belong to the shared schema.

-- Who wrote a remark comes from the login. Only that login changes it; it goes away by that login or by a person.
DEFINE FUNCTION OVERWRITE fn::remarks_own($principal: option<record<principals>>) {
    RETURN $principal != NONE AND $principal = $auth.principal_id;
};

-- A talk about some lines.
DEFINE TABLE OVERWRITE remark_threads SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')
                FOR create, update, delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write');
DEFINE FIELD OVERWRITE workspace_id ON TABLE remark_threads TYPE record<workspaces> READONLY REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE kind ON TABLE remark_threads TYPE 'file' | 'note' READONLY;
-- The computer that the file is on; empty for a note.
DEFINE FIELD OVERWRITE computer ON TABLE remark_threads TYPE string READONLY;
-- The full path of the file, or the id of the note.
DEFINE FIELD OVERWRITE name ON TABLE remark_threads TYPE string;
-- The first and the last line, from 0, and their text, by which they are found again after a change elsewhere.
DEFINE FIELD OVERWRITE first ON TABLE remark_threads TYPE int;
DEFINE FIELD OVERWRITE last ON TABLE remark_threads TYPE int;
DEFINE FIELD OVERWRITE quote ON TABLE remark_threads TYPE string;
-- Who resolved it, as it was called then.
DEFINE FIELD OVERWRITE resolved_by ON TABLE remark_threads TYPE option<string>;
DEFINE INDEX OVERWRITE remark_threads_on ON TABLE remark_threads FIELDS workspace_id, kind, computer, name;

DEFINE TABLE OVERWRITE remarks SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')
                FOR create, update WHERE fn::remarks_own(principal)
                    AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE (fn::remarks_own(principal) OR $auth.principal_id.principal_kind = 'human_account')
                    AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write');
DEFINE FIELD OVERWRITE workspace_id ON TABLE remarks TYPE record<workspaces> READONLY REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE thread ON TABLE remarks TYPE record<remark_threads> READONLY REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE principal ON TABLE remarks TYPE record<principals> READONLY;
-- As it was called when it wrote this.
DEFINE FIELD OVERWRITE author ON TABLE remarks TYPE string READONLY;
DEFINE FIELD OVERWRITE is_model ON TABLE remarks TYPE bool READONLY;
DEFINE FIELD OVERWRITE at ON TABLE remarks TYPE datetime DEFAULT time::now() READONLY;
DEFINE FIELD OVERWRITE changed ON TABLE remarks TYPE option<datetime>;
DEFINE FIELD OVERWRITE text ON TABLE remarks TYPE string ASSERT string::trim($value) != '';
DEFINE INDEX OVERWRITE remarks_thread ON TABLE remarks FIELDS thread;
