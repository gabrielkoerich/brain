; The grammar's tags.scm finds plain and method calls only, so this adds path calls, the types a file names and the paths it calls through

(type_identifier) @name @reference.type

(scoped_identifier
  path: (identifier) @name) @reference.type

(scoped_type_identifier
  path: (identifier) @name) @reference.type

(call_expression
  function: (scoped_identifier
    name: (identifier) @name)) @reference.call
