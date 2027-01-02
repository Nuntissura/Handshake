[
  "abstract" "and" "begin" "class" "default" "delegate" "end" "enum" "exception" "get" "global" "inherit" "inline"
  "interface" "member" "module" "mutable" "namespace" "new" "of" "open" "override"
  "rec" "set" "static" "struct" "type" "val" "when" "with"
] @keyword
(access_modifier) @keyword
[(simple_type) (type_name)] @type
(attribute) @attribute
[(string) (triple_quoted_string) (verbatim_string) (char)] @string
[(int16) (int32) (int64) (uint16) (uint32) (uint64) (float) (decimal)] @number
[(line_comment) (block_comment) (xml_doc)] @comment
(value_definition (value_declaration_left) @function)
