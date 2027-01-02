-- Earlier versions of files and own spelling words (MT-283). Every row belongs to one account; another account sees
-- nothing of it, also not in a count. Only the login of a person writes. What a model may read, the route decides per
-- file. The functions fn::mt154_account_row and the tables local_accounts and principals belong to the shared schema.

DEFINE FUNCTION OVERWRITE fn::editor_store_person($owner: option<record<local_accounts>>, $capability: string) {
    RETURN fn::mt154_account_row($owner, $capability) AND $auth.principal_id.principal_kind = 'human_account';
};

-- The bytes of a version, compressed. Equal content is one row of the account: its id is [owner, sha256].
DEFINE TABLE OVERWRITE editor_version_contents SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt154_account_row(owner, 'fs.read')
                FOR create, delete WHERE fn::editor_store_person(owner, 'fs.write')
                FOR update NONE;
DEFINE FIELD OVERWRITE owner ON TABLE editor_version_contents TYPE record<local_accounts> READONLY;
DEFINE FIELD OVERWRITE packed ON TABLE editor_version_contents TYPE bytes READONLY;

-- A version of a file. Its id is [owner, version].
DEFINE TABLE OVERWRITE editor_file_versions SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt154_account_row(owner, 'fs.read')
                FOR create, update, delete WHERE fn::editor_store_person(owner, 'fs.write');
DEFINE FIELD OVERWRITE owner ON TABLE editor_file_versions TYPE record<local_accounts> READONLY;
DEFINE FIELD OVERWRITE version ON TABLE editor_file_versions TYPE string READONLY;
DEFINE FIELD OVERWRITE computer ON TABLE editor_file_versions TYPE string READONLY;
DEFINE FIELD OVERWRITE project ON TABLE editor_file_versions TYPE string;
DEFINE FIELD OVERWRITE name ON TABLE editor_file_versions TYPE string;
DEFINE FIELD OVERWRITE at ON TABLE editor_file_versions TYPE int READONLY;
DEFINE FIELD OVERWRITE since ON TABLE editor_file_versions TYPE int READONLY;
DEFINE FIELD OVERWRITE why ON TABLE editor_file_versions TYPE 'before' | 'saved' | 'put_back' READONLY;
DEFINE FIELD OVERWRITE missed ON TABLE editor_file_versions TYPE int READONLY;
DEFINE FIELD OVERWRITE size ON TABLE editor_file_versions TYPE int READONLY;
DEFINE FIELD OVERWRITE hash ON TABLE editor_file_versions TYPE string READONLY;
DEFINE FIELD OVERWRITE content ON TABLE editor_file_versions TYPE record<editor_version_contents> READONLY;
-- The compressed size, so that cleaning up does not read the content.
DEFINE FIELD OVERWRITE packed_size ON TABLE editor_file_versions TYPE int READONLY;
-- The newest version of its file. No limit removes it.
DEFINE FIELD OVERWRITE newest ON TABLE editor_file_versions TYPE bool;
DEFINE INDEX OVERWRITE editor_file_versions_file ON TABLE editor_file_versions FIELDS owner, computer, project, name, at;
DEFINE INDEX OVERWRITE editor_file_versions_age ON TABLE editor_file_versions FIELDS owner, newest, at;
DEFINE INDEX OVERWRITE editor_file_versions_content ON TABLE editor_file_versions FIELDS content;

-- The compressed bytes of an account together. Its id is the account.
DEFINE TABLE OVERWRITE editor_version_use SCHEMAFULL
    PERMISSIONS FOR select, create, update WHERE fn::editor_store_person(owner, 'fs.write')
                FOR delete NONE;
DEFINE FIELD OVERWRITE owner ON TABLE editor_version_use TYPE record<local_accounts> READONLY;
DEFINE FIELD OVERWRITE bytes ON TABLE editor_version_use TYPE int;

-- A spelling word of a person. Its id is [owner, word].
DEFINE TABLE OVERWRITE editor_own_words SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::editor_store_person(owner, 'fs.read')
                FOR create, delete WHERE fn::editor_store_person(owner, 'fs.write')
                FOR update NONE;
DEFINE FIELD OVERWRITE owner ON TABLE editor_own_words TYPE record<local_accounts> READONLY;
DEFINE FIELD OVERWRITE word ON TABLE editor_own_words TYPE string READONLY;
DEFINE FIELD OVERWRITE added ON TABLE editor_own_words TYPE datetime DEFAULT time::now() READONLY;
DEFINE INDEX OVERWRITE editor_own_words_owner ON TABLE editor_own_words FIELDS owner;
