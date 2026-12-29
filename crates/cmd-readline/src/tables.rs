//! Fixed lists for tab completion.

pub const KINDS: [&str; 15] = [
    "Text", "History", "Command", "ProviderItem", "ProviderContainer", "Property", "Method", "ParameterName", "ParameterValue", "Variable", "Namespace", "Type", "Keyword", "DynamicKeyword", "Event",
];

pub const ENCODINGS: [&str; 11] = ["ansi", "ascii", "bigendianunicode", "bigendianutf32", "oem", "unicode", "utf7", "utf8", "utf8BOM", "utf8NoBOM", "utf32"];

pub const HELP_KEYWORDS: [&str; 15] = [
    "COMPONENT", "DESCRIPTION", "EXAMPLE", "EXTERNALHELP", "FORWARDHELPCATEGORY", "FORWARDHELPTARGETNAME", "FUNCTIONALITY", "INPUTS", "LINK", "NOTES", "OUTPUTS", "PARAMETER", "REMOTEHELPRUNSPACE", "ROLE", "SYNOPSIS",
];

pub const REQUIRES: &[(&str, &str)] = &[
    ("Modules", "[string] or [hashtable]\nModules the script needs."),
    ("PSEdition", "[string]\nEdition the script needs: Core or Desktop."),
    ("RunAsAdministrator", "[switch]\nThe script needs an elevated session."),
    ("Version", "[version]\nLowest language version that can run the script."),
];

/// Lowercase name, named arguments with their type, usual spelling.
pub const ATTRIBUTES: &[(&str, &[&str], &str)] = &[
    (
        "parameter",
        &[
            "Position System.Int32",
            "ParameterSetName",
            "Mandatory System.Boolean",
            "ValueFromPipeline System.Boolean",
            "ValueFromPipelineByPropertyName System.Boolean",
            "ValueFromRemainingArguments System.Boolean",
            "HelpMessage",
            "HelpMessageBaseName",
            "HelpMessageResourceId",
            "DontShow System.Boolean",
        ],
        "Parameter",
    ),
    (
        "cmdletbinding",
        &[
            "PositionalBinding System.Boolean",
            "DefaultParameterSetName",
            "SupportsShouldProcess System.Boolean",
            "SupportsPaging System.Boolean",
            "SupportsTransactions System.Boolean",
            "ConfirmImpact System.Management.Automation.ConfirmImpact",
            "HelpUri",
            "RemotingCapability System.Management.Automation.RemotingCapability",
        ],
        "CmdletBinding",
    ),
    ("outputtype", &["ProviderCmdlet", "ParameterSetName System.String[]"], "OutputType"),
    ("validateset", &["ErrorMessage", "IgnoreCase System.Boolean"], "ValidateSet"),
    ("validatepattern", &["ErrorMessage", "Options System.Text.RegularExpressions.RegexOptions"], "ValidatePattern"),
    ("validatescript", &["ErrorMessage"], "ValidateScript"),
    ("validaterange", &[], "ValidateRange"),
    ("validatelength", &[], "ValidateLength"),
    ("validatecount", &[], "ValidateCount"),
    ("validatenotnull", &[], "ValidateNotNull"),
    ("validatenotnullorempty", &[], "ValidateNotNullOrEmpty"),
    ("validatenotnullorwhitespace", &[], "ValidateNotNullOrWhiteSpace"),
    ("alias", &[], "Alias"),
    ("allownull", &[], "AllowNull"),
    ("allowemptystring", &[], "AllowEmptyString"),
    ("allowemptycollection", &[], "AllowEmptyCollection"),
    ("argumentcompleter", &[], "ArgumentCompleter"),
    ("argumentcompletions", &[], "ArgumentCompletions"),
    ("supportswildcards", &[], "SupportsWildcards"),
];

/// Names that exist only in certain places or are never listed.
pub const SPECIAL_VARS: [&str; 16] = [
    "_", "args", "foreach", "input", "LASTEXITCODE", "Matches", "MyInvocation", "PSBoundParameters", "PSCmdlet", "PSCommandPath", "PSDebugContext", "PSItem", "PSScriptRoot", "PSSenderInfo", "switch", "this",
];

/// Computed when they are read, so they are in no list of variables.
pub const AUTOMATIC: &[(&str, &str)] = &[
    ("?", "[bool]"),
    ("ExecutionContext", "[EngineIntrinsics]"),
    ("false", "[bool]"),
    ("Host", "[PSHost]"),
    ("null", ""),
    ("PSCulture", "[string]"),
    ("PSStyle", "[PSStyle]"),
    ("PSUICulture", "[string]"),
    ("PSVersionTable", "[PSVersionHashTable]"),
    ("PWD", "[PathInfo]"),
    ("true", "[bool]"),
];

/// Generic types with arguments for a test whether they exist.
pub const GENERICS: &[(&str, &str)] = &[
    ("System.Collections.Generic.Dictionary", "string,int"),
    ("System.Collections.Generic.HashSet", "int"),
    ("System.Collections.Generic.KeyValuePair", "string,int"),
    ("System.Collections.Generic.LinkedList", "int"),
    ("System.Collections.Generic.List", "int"),
    ("System.Collections.Generic.Queue", "int"),
    ("System.Collections.Generic.SortedDictionary", "string,int"),
    ("System.Collections.Generic.SortedList", "string,int"),
    ("System.Collections.Generic.SortedSet", "int"),
    ("System.Collections.Generic.Stack", "int"),
    ("System.Collections.Concurrent.ConcurrentBag", "int"),
    ("System.Collections.Concurrent.ConcurrentDictionary", "string,int"),
    ("System.Collections.Concurrent.ConcurrentQueue", "int"),
    ("System.Collections.ObjectModel.Collection", "int"),
];

pub const VARIABLES: &[(&str, &str)] = &[
    ("?", "Whether the last command succeeded"),
    ("ConfirmPreference", "Impact from which commands ask before they run"),
    ("DebugPreference", "What happens with debug messages"),
    ("ErrorActionPreference", "What happens after an error that does not end the command"),
    ("ErrorView", "How errors are displayed"),
    ("false", "Boolean false"),
    ("FormatEnumerationLimit", "Number of collection elements shown in tables and lists"),
    ("HOME", "Folder of the current user"),
    ("Host", "The program that runs this session"),
    ("InformationPreference", "What happens with information messages"),
    ("MaximumHistoryCount", "Number of commands kept in the session history"),
    ("NestedPromptLevel", "Depth of nested prompts"),
    ("null", "No value"),
    ("OutputEncoding", "Encoding of text piped to programs"),
    ("PID", "Process number of this session"),
    ("PROFILE", "Script that runs when a session starts"),
    ("ProgressPreference", "What happens with progress messages"),
    ("PSCulture", "Culture of the session"),
    ("PSDefaultParameterValues", "Default values for parameters"),
    ("PSHOME", "Folder of this program"),
    ("PSStyle", "Colours and styles of the output"),
    ("PSUICulture", "Language of the user interface"),
    ("PSVersionTable", "Version details of this session"),
    ("PWD", "Current location"),
    ("ShellId", "Name of this shell"),
    ("true", "Boolean true"),
    ("VerbosePreference", "What happens with verbose messages"),
    ("WarningPreference", "What happens with warnings"),
    ("WhatIfPreference", "Whether commands only tell what they would do"),
];

const EQ: &str = "Equal";
const NE: &str = "Not equal";
const GT: &str = "Greater than";
const GE: &str = "Greater than or equal";
const LT: &str = "Less than";
const LE: &str = "Less than or equal";
const LIKE: &str = "Matches a wildcard pattern";
const NOTLIKE: &str = "Does not match a wildcard pattern";
const MATCH: &str = "Matches a regular expression";
const NOTMATCH: &str = "Does not match a regular expression";
const CONTAINS: &str = "The list on the left contains the value";
const NOTCONTAINS: &str = "The list on the left does not contain the value";
const IN: &str = "The value is in the list on the right";
const NOTIN: &str = "The value is not in the list on the right";
const REPLACE: &str = "Replaces matches of a regular expression";
const SPLIT: &str = "Splits text at a pattern";

pub const OPERATORS: &[(&str, &str)] = &[
    ("and", "True when both sides are true"),
    ("as", "Converts to a type, or gives nothing when that fails"),
    ("band", "Bitwise and"),
    ("bnot", "Bitwise not"),
    ("bor", "Bitwise or"),
    ("bxor", "Bitwise exclusive or"),
    ("ccontains", CONTAINS),
    ("ceq", EQ),
    ("cge", GE),
    ("cgt", GT),
    ("cin", IN),
    ("cle", LE),
    ("clike", LIKE),
    ("clt", LT),
    ("cmatch", MATCH),
    ("cne", NE),
    ("cnotcontains", NOTCONTAINS),
    ("cnotin", NOTIN),
    ("cnotlike", NOTLIKE),
    ("cnotmatch", NOTMATCH),
    ("contains", CONTAINS),
    ("creplace", REPLACE),
    ("csplit", SPLIT),
    ("eq", EQ),
    ("f", "Formats values with a format string"),
    ("ge", GE),
    ("gt", GT),
    ("icontains", CONTAINS),
    ("ieq", EQ),
    ("ige", GE),
    ("igt", GT),
    ("iin", IN),
    ("ile", LE),
    ("ilike", LIKE),
    ("ilt", LT),
    ("imatch", MATCH),
    ("in", IN),
    ("ine", NE),
    ("inotcontains", NOTCONTAINS),
    ("inotin", NOTIN),
    ("inotlike", NOTLIKE),
    ("inotmatch", NOTMATCH),
    ("ireplace", REPLACE),
    ("is", "The value has this type"),
    ("isnot", "The value does not have this type"),
    ("isplit", SPLIT),
    ("join", "Joins a list with a separator"),
    ("le", LE),
    ("like", LIKE),
    ("lt", LT),
    ("match", MATCH),
    ("ne", NE),
    ("not", "Turns true into false and false into true"),
    ("notcontains", NOTCONTAINS),
    ("notin", NOTIN),
    ("notlike", NOTLIKE),
    ("notmatch", NOTMATCH),
    ("or", "True when one of the sides is true"),
    ("replace", REPLACE),
    ("shl", "Shifts bits to the left"),
    ("shr", "Shifts bits to the right"),
    ("split", SPLIT),
    ("xor", "True when exactly one side is true"),
];

const NAME: (&str, &str) = ("Name", "[string]\nName of the property.");
const EXPR: (&str, &str) = ("Expression", "[scriptblock]\nComputes the value of the property.");
const LABEL: (&str, &str) = ("Label", "[string]\nHeading of the property.");
const FORMAT: (&str, &str) = ("FormatString", "[string]\nFormat of the value.");

/// Commands, start of the parameter name, keys.
#[allow(clippy::type_complexity)]
pub const HASH_KEYS: &[(&str, &str, &[(&str, &str)])] = &[
    ("select-object", "", &[NAME, EXPR]),
    ("format-table", "", &[EXPR, FORMAT, LABEL, ("Width", "[int]\nWidth of the column."), ("Alignment", "[string]\nLeft, Center or Right.")]),
    ("format-list", "", &[EXPR, FORMAT, LABEL]),
    ("format-wide", "", &[EXPR, FORMAT]),
    ("format-custom", "", &[EXPR, ("Depth", "[int]\nNumber of levels shown.")]),
    ("sort-object", "", &[EXPR, ("Ascending", "[bool]\nSmallest value first."), ("Descending", "[bool]\nLargest value first.")]),
    ("group-object compare-object convertto-html measure-object", "", &[EXPR]),
    (
        "get-winevent",
        "filterhashtable",
        &[
            ("LogName", "[string[]]\nLogs to read."),
            ("ProviderName", "[string[]]\nSources of the events."),
            ("Path", "[string[]]\nLog files to read."),
            ("Keywords", "[long[]]\nKeywords of the events."),
            ("ID", "[int[]]\nEvent numbers."),
            ("Level", "[int[]]\nImportance: 1 critical, 2 error, 3 warning, 4 information."),
            ("StartTime", "[datetime]\nEvents from this time on."),
            ("EndTime", "[datetime]\nEvents up to this time."),
            ("UserID", "[string]\nUser the event belongs to."),
            ("Data", "[string[]]\nText in the event data."),
            ("SuppressHashFilter", "[hashtable]\nEvents to leave out."),
        ],
    ),
    (
        "set-psreadlineoption",
        "colors",
        &[
            ("Command", "Command names"),
            ("Comment", "Comments"),
            ("ContinuationPrompt", "Prompt of further lines"),
            ("Default", "Everything else"),
            ("Emphasis", "Matching text in a search"),
            ("Error", "Errors in the prompt"),
            ("InlinePrediction", "Suggested text"),
            ("Keyword", "Keywords"),
            ("ListPrediction", "Marker and source in the list of suggestions"),
            ("ListPredictionSelected", "Selected suggestion"),
            ("ListPredictionTooltip", "Tooltip in the list of suggestions"),
            ("Member", "Member names"),
            ("Number", "Numbers"),
            ("Operator", "Operators"),
            ("Parameter", "Parameter names"),
            ("Selection", "Selected text"),
            ("String", "Strings"),
            ("Type", "Type names"),
            ("Variable", "Variables"),
        ],
    ),
];
