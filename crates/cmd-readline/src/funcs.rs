//! The editing functions that keys can be bound to, and the default key
//! tables of the three edit modes. Function names follow PSReadLine so that
//! existing profiles work.

use crate::keys::{parse_chord, Chord};
use rustc_hash::FxHashMap;

macro_rules! funcs {
    ($($n:ident $g:literal $d:literal;)*) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub enum Func { $($n),* }
        /// Function, name, group and description.
        pub const ALL: &[(Func, &str, u8, &str)] = &[$((Func::$n, stringify!($n), $g, $d)),*];
    };
}

pub const GROUPS: [&str; 9] = ["Basic", "CursorMovement", "History", "Completion", "Prediction", "Miscellaneous", "Selection", "Search", "Custom"];
pub const GROUP_TITLES: [&str; 9] = [
    "Basic editing functions",
    "Cursor movement functions",
    "History functions",
    "Completion functions",
    "Prediction functions",
    "Miscellaneous functions",
    "Selection functions",
    "Search functions",
    "User defined functions",
];

funcs! {
    Abort 0 "Stop the current action, such as a history search";
    AcceptAndGetNext 0 "Run the input and load the history entry after it for the next prompt";
    AcceptLine 0 "Run the input, or start a new line while the input is incomplete";
    AddLine 0 "Start a new line without running the input";
    BackwardDeleteChar 0 "Delete the character left of the cursor";
    BackwardDeleteInput 0 "Delete everything left of the cursor";
    BackwardDeleteLine 0 "Delete from the start of the line to the cursor";
    BackwardDeleteWord 0 "Delete the word left of the cursor";
    BackwardKillInput 0 "Cut everything left of the cursor to the kill ring";
    BackwardKillLine 0 "Cut from the start of the line to the cursor to the kill ring";
    BackwardKillWord 0 "Cut from the start of the word to the cursor to the kill ring";
    BackwardReplaceChar 0 "Delete the character left of the cursor and switch to insert mode";
    CancelLine 0 "Give up the input and show a new prompt";
    CapitalizeWord 0 "Make the next word start with a capital letter";
    Copy 0 "Copy the selection, or the whole input, to the clipboard";
    CopyOrCancelLine 0 "Copy the selection, or give up the input when nothing is selected";
    Cut 0 "Move the selection to the clipboard";
    DeleteChar 0 "Delete the character at the cursor";
    DeleteCharOrExit 0 "Delete the character at the cursor, or leave the shell when the input is empty";
    DeleteEndOfBuffer 0 "Delete the current line and all lines after it";
    DeleteEndOfWord 0 "Delete to the end of the word";
    DeleteLine 0 "Delete the current line";
    DeleteLineToFirstChar 0 "Delete from the first visible character of the line to the cursor";
    DeleteNextLines 0 "Delete the current line and the lines below it";
    DeletePreviousLines 0 "Delete the current line and the lines above it";
    DeleteToEnd 0 "Delete from the cursor to the end of the line";
    DeleteWord 0 "Delete to the start of the next word";
    DowncaseWord 0 "Make the next word lower case";
    ForwardDeleteInput 0 "Delete everything right of the cursor";
    ForwardDeleteLine 0 "Delete from the cursor to the end of the line";
    InsertLineAbove 0 "Open an empty line above the current one";
    InsertLineBelow 0 "Open an empty line below the current one";
    InvertCase 0 "Switch the case of the character at the cursor and move on";
    KillLine 0 "Cut from the cursor to the end of the input to the kill ring";
    KillRegion 0 "Cut the text between the cursor and the mark to the kill ring";
    KillWord 0 "Cut from the cursor to the end of the word to the kill ring";
    Paste 0 "Insert the clipboard text";
    PasteAfter 0 "Insert the Vi register after the cursor";
    PasteBefore 0 "Insert the Vi register before the cursor";
    PrependAndAccept 0 "Put the typed character in front of the input and run it";
    Redo 0 "Repeat the edit that was undone last";
    RepeatLastCommand 0 "Repeat the last change";
    ReplaceChar 0 "Delete the character at the cursor and switch to insert mode";
    ReplaceCharInPlace 0 "Replace the character at the cursor with the next one typed";
    RevertLine 0 "Undo all edits of the input";
    SelfInsert 0 "Insert the typed character";
    ShellBackwardKillWord 0 "Cut from the start of the token to the cursor to the kill ring";
    ShellKillWord 0 "Cut from the cursor to the end of the token to the kill ring";
    SwapCharacters 0 "Swap the characters left of and at the cursor";
    Undo 0 "Take back the last edit";
    UndoAll 0 "Take back all edits of the input";
    UnixWordRubout 0 "Cut back to the previous blank to the kill ring";
    UpcaseWord 0 "Make the next word upper case";
    ValidateAndAcceptLine 0 "Check the input for errors and run it when there are none";
    ViAcceptLine 0 "Run the input and return to insert mode";
    ViAcceptLineOrExit 0 "Run the input, or leave the shell when the input is empty";
    ViAppendLine 0 "Open a line below the current one in insert mode";
    ViBackwardDeleteGlob 0 "Delete back to the start of the blank-separated word";
    ViBackwardGlob 0 "Move to the start of the blank-separated word";
    ViBackwardReplaceGlob 0 "Replace back to the start of the blank-separated word";
    ViBackwardReplaceLine 0 "Replace from the start of the line to the cursor";
    ViBackwardReplaceLineToFirstChar 0 "Replace from the first visible character of the line to the cursor";
    ViBackwardReplaceWord 0 "Replace back to the start of the word";
    ChordViTextObject 0 "Change a text object, such as the inside of quotes";
    ViDGChord 0 "Delete to the first line";
    ViDeleteBrace 0 "Delete up to the matching bracket";
    ViDeleteEndOfGlob 0 "Delete to the end of the blank-separated word";
    ViDeleteGlob 0 "Delete to the start of the next blank-separated word";
    ViDeleteToBeforeChar 0 "Delete up to the next occurrence of a character";
    ViDeleteToBeforeCharBackward 0 "Delete back to just after the previous occurrence of a character";
    ViDeleteToChar 0 "Delete up to and including the next occurrence of a character";
    ViDeleteToCharBackward 0 "Delete back to and including the previous occurrence of a character";
    ViInsertAtBegining 0 "Insert at the start of the line";
    ViInsertAtEnd 0 "Insert at the end of the line";
    ViInsertLine 0 "Open a line above the current one in insert mode";
    ViInsertWithAppend 0 "Insert after the cursor";
    ViInsertWithDelete 0 "Delete the character at the cursor and insert";
    ViJoinLines 0 "Join the current line with the next one";
    ViReplaceBrace 0 "Replace up to the matching bracket";
    ViReplaceEndOfGlob 0 "Replace to the end of the blank-separated word";
    ViReplaceEndOfWord 0 "Replace to the end of the word";
    ViReplaceGlob 0 "Replace the blank-separated word";
    ViReplaceLine 0 "Replace the current line";
    ViReplaceToBeforeChar 0 "Replace up to the next occurrence of a character";
    ViReplaceToBeforeCharBackward 0 "Replace back to just after the previous occurrence of a character";
    ViReplaceToChar 0 "Replace up to and including the next occurrence of a character";
    ViReplaceToCharBackward 0 "Replace back to and including the previous occurrence of a character";
    ViReplaceToEnd 0 "Replace to the end of the line";
    ViReplaceUntilEsc 0 "Overwrite characters until Escape is pressed";
    ViReplaceWord 0 "Replace the word";
    ViYankBeginningOfLine 0 "Copy from the start of the line to the cursor";
    ViYankEndOfGlob 0 "Copy to the end of the blank-separated word";
    ViYankEndOfWord 0 "Copy to the end of the word";
    ViYankLeft 0 "Copy the character left of the cursor";
    ViYankLine 0 "Copy the current line";
    ViYankNextGlob 0 "Copy to the start of the next blank-separated word";
    ViYankNextWord 0 "Copy to the start of the next word";
    ViYankPercent 0 "Copy up to the matching bracket";
    ViYankPreviousGlob 0 "Copy back to the start of the blank-separated word";
    ViYankPreviousWord 0 "Copy back to the start of the word";
    ViYankRight 0 "Copy the character at the cursor";
    ViYankToEndOfLine 0 "Copy to the end of the line";
    ViYankToFirstChar 0 "Copy from the first visible character of the line to the cursor";
    Yank 0 "Insert the text that was cut last";
    YankLastArg 0 "Insert the last argument of the previous command";
    YankNthArg 0 "Insert the first argument of the previous command";
    YankPop 0 "Replace the inserted text with an older entry of the kill ring";
    BackwardChar 1 "Move left by one character";
    BackwardWord 1 "Move to the start of the current or previous word";
    BeginningOfLine 1 "Move to the start of the line, then to the start of the input";
    EndOfLine 1 "Move to the end of the line, then to the end of the input";
    ForwardChar 1 "Move right by one character, or accept the suggestion at the end";
    ForwardWord 1 "Move to the end of the current or next word";
    GotoBrace 1 "Move to the matching bracket";
    GotoColumn 1 "Move to the column given as numeric argument";
    GotoFirstNonBlankOfLine 1 "Move to the first visible character of the line";
    MoveToEndOfLine 1 "Move to the last character of the line";
    MoveToFirstLine 1 "Move to the first line of the input";
    MoveToLastLine 1 "Move to the last line of the input";
    NextLine 1 "Move down one line of the input";
    NextWord 1 "Move to the start of the next word";
    NextWordEnd 1 "Move to the end of the next word";
    PreviousLine 1 "Move up one line of the input";
    ShellBackwardWord 1 "Move to the start of the current or previous token";
    ShellForwardWord 1 "Move to the end of the current or next token";
    ShellNextWord 1 "Move to the start of the next token";
    ViBackwardChar 1 "Move left by one character within the line";
    ViBackwardWord 1 "Move to the start of the current or previous word";
    ViEndOfGlob 1 "Move to the end of the blank-separated word";
    ViEndOfPreviousGlob 1 "Move to the end of the previous blank-separated word";
    ViForwardChar 1 "Move right by one character within the line";
    ViGotoBrace 1 "Move to the matching bracket";
    ViNextGlob 1 "Move to the start of the next blank-separated word";
    ViNextWord 1 "Move to the start of the next word";
    BeginningOfHistory 2 "Load the oldest history entry";
    ClearHistory 2 "Forget the history of the editor in this session";
    EndOfHistory 2 "Return to the input that was being typed";
    ForwardSearchHistory 2 "Search the history from old to new while typing";
    HistorySearchBackward 2 "Load the previous history entry that starts with the text before the cursor";
    HistorySearchForward 2 "Load the next history entry that starts with the text before the cursor";
    NextHistory 2 "Load the next history entry";
    PreviousHistory 2 "Load the previous history entry";
    ReverseSearchHistory 2 "Search the history from new to old while typing";
    ViSearchHistoryBackward 2 "Search the history for the text typed at the bottom";
    Complete 3 "Complete as far as it is unambiguous and list the candidates on the second press";
    MenuComplete 3 "Choose a completion from a menu";
    PossibleCompletions 3 "List the possible completions";
    TabCompleteNext 3 "Insert the next completion";
    TabCompletePrevious 3 "Insert the previous completion";
    ViTabCompleteNext 3 "Insert the next completion in Vi insert mode";
    ViTabCompletePrevious 3 "Insert the previous completion in Vi insert mode";
    AcceptNextSuggestionWord 4 "Take the next word of the suggestion";
    AcceptSuggestion 4 "Take the whole suggestion";
    NextSuggestion 4 "Select the next entry of the suggestion list";
    PreviousSuggestion 4 "Select the previous entry of the suggestion list";
    ShowFullPredictionTooltip 4 "Show the complete text of the selected suggestion";
    SwitchPredictionView 4 "Switch between suggestions in the line and as a list";
    CaptureScreen 5 "Copy lines of the screen to the clipboard";
    ClearScreen 5 "Clear the screen and show the prompt at the top";
    DigitArgument 5 "Start or extend the numeric argument of the next function";
    InvokePrompt 5 "Run the prompt function again and redraw";
    ScrollDisplayDown 5 "Scroll down by one screen";
    ScrollDisplayDownLine 5 "Scroll down by one line";
    ScrollDisplayToCursor 5 "Scroll to the cursor";
    ScrollDisplayTop 5 "Scroll to the top";
    ScrollDisplayUp 5 "Scroll up by one screen";
    ScrollDisplayUpLine 5 "Scroll up by one line";
    ShowCommandHelp 5 "Show the help of the command at the cursor";
    ShowKeyBindings 5 "List all key bindings";
    ShowParameterHelp 5 "Show the help of the parameter at the cursor";
    ViCommandMode 5 "Switch to Vi command mode";
    ViDigitArgumentInChord 5 "Read a number after the first key of a Vi command";
    ViEditVisually 5 "Edit the input in the program named by VISUAL or EDITOR";
    ViExit 5 "Leave the shell";
    ViInsertMode 5 "Switch to Vi insert mode";
    WhatIsKey 5 "Show what the next key is bound to";
    ExchangePointAndMark 6 "Swap the cursor and the mark";
    SelectAll 6 "Select the whole input";
    SelectBackwardChar 6 "Extend the selection by one character to the left";
    SelectBackwardsLine 6 "Extend the selection to the start of the line";
    SelectBackwardWord 6 "Extend the selection to the start of the word";
    SelectCommandArgument 6 "Select the arguments of the command one after the other";
    SelectForwardChar 6 "Extend the selection by one character to the right";
    SelectForwardWord 6 "Extend the selection to the end of the word";
    SelectLine 6 "Extend the selection to the end of the line";
    SelectNextWord 6 "Extend the selection to the start of the next word";
    SelectShellBackwardWord 6 "Extend the selection to the start of the token";
    SelectShellForwardWord 6 "Extend the selection to the end of the token";
    SelectShellNextWord 6 "Extend the selection to the start of the next token";
    SetMark 6 "Remember the cursor position";
    CharacterSearch 7 "Move to the next occurrence of the character typed next";
    CharacterSearchBackward 7 "Move to the previous occurrence of the character typed next";
    RepeatLastCharSearch 7 "Repeat the last character search";
    RepeatLastCharSearchBackwards 7 "Repeat the last character search in the other direction";
    RepeatSearch 7 "Repeat the last history search";
    RepeatSearchBackward 7 "Repeat the last history search in the other direction";
    SearchChar 7 "Move to the next occurrence of a character";
    SearchCharBackward 7 "Move to the previous occurrence of a character";
    SearchCharBackwardWithBackoff 7 "Move to just after the previous occurrence of a character";
    SearchCharWithBackoff 7 "Move to just before the next occurrence of a character";
    SearchForward 7 "Search the history from old to new for the text typed at the bottom";
}

impl Func {
    fn row(self) -> &'static (Func, &'static str, u8, &'static str) {
        &ALL[self as usize]
    }
    pub fn name(self) -> &'static str {
        self.row().1
    }
    pub fn group(self) -> u8 {
        self.row().2
    }
    pub fn description(self) -> &'static str {
        self.row().3
    }
    pub fn parse(s: &str) -> Option<Func> {
        ALL.iter().find(|x| x.1.eq_ignore_ascii_case(s)).map(|x| x.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum EditMode {
    #[default]
    Windows,
    Emacs,
    Vi,
}

/// What a chord does.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Do(Func),
    /// Index into the table of script handlers.
    Script(usize),
}

pub type Bindings = FxHashMap<Chord, Action>;

const DIGITS: &str = "Alt+0=DigitArgument Alt+1=DigitArgument Alt+2=DigitArgument Alt+3=DigitArgument Alt+4=DigitArgument Alt+5=DigitArgument Alt+6=DigitArgument Alt+7=DigitArgument Alt+8=DigitArgument Alt+9=DigitArgument Alt+-=DigitArgument";

const WINDOWS: &str = "\
Enter=AcceptLine Shift+Enter=AddLine Ctrl+Enter=InsertLineAbove Shift+Ctrl+Enter=InsertLineBelow Escape=RevertLine \
Backspace=BackwardDeleteChar Ctrl+h=BackwardDeleteChar Delete=DeleteChar Ctrl+Home=BackwardDeleteInput Ctrl+End=ForwardDeleteInput \
Ctrl+Backspace=BackwardKillWord Ctrl+w=BackwardKillWord Ctrl+Delete=KillWord Alt+d=KillWord \
Ctrl+C=Copy Ctrl+c=CopyOrCancelLine Ctrl+x=Cut Ctrl+v=Paste Shift+Insert=Paste Ctrl+z=Undo Ctrl+y=Redo Alt+.=YankLastArg \
LeftArrow=BackwardChar RightArrow=ForwardChar Ctrl+LeftArrow=BackwardWord Ctrl+RightArrow=NextWord Home=BeginningOfLine End=EndOfLine Ctrl+]=GotoBrace \
UpArrow=PreviousHistory DownArrow=NextHistory F8=HistorySearchBackward Shift+F8=HistorySearchForward Ctrl+r=ReverseSearchHistory Ctrl+s=ForwardSearchHistory Alt+F7=ClearHistory \
Tab=TabCompleteNext Shift+Tab=TabCompletePrevious Ctrl+Spacebar=MenuComplete Ctrl+@=MenuComplete F2=SwitchPredictionView F4=ShowFullPredictionTooltip \
Ctrl+l=ClearScreen PageDown=ScrollDisplayDown PageUp=ScrollDisplayUp Ctrl+PageDown=ScrollDisplayDownLine Ctrl+PageUp=ScrollDisplayUpLine \
F1=ShowCommandHelp Alt+h=ShowParameterHelp Ctrl+Alt+?=ShowKeyBindings Alt+?=WhatIsKey \
Ctrl+a=SelectAll Shift+LeftArrow=SelectBackwardChar Shift+RightArrow=SelectForwardChar Shift+Home=SelectBackwardsLine Shift+End=SelectLine \
Shift+Ctrl+LeftArrow=SelectBackwardWord Shift+Ctrl+RightArrow=SelectNextWord Alt+a=SelectCommandArgument F3=CharacterSearch Shift+F3=CharacterSearchBackward";

const EMACS: &str = "\
Enter=AcceptLine Shift+Enter=AddLine Ctrl+m=ValidateAndAcceptLine Ctrl+g=Abort Ctrl+o=AcceptAndGetNext Ctrl+c=CopyOrCancelLine Ctrl+d=DeleteCharOrExit \
Backspace=BackwardDeleteChar Ctrl+h=BackwardDeleteChar Ctrl+Backspace=BackwardDeleteChar Delete=DeleteChar \
Ctrl+u=BackwardKillInput Ctrl+x,Backspace=BackwardKillInput Ctrl+k=KillLine Alt+Backspace=BackwardKillWord Escape,Backspace=BackwardKillWord Alt+d=KillWord Escape,d=KillWord Ctrl+w=UnixWordRubout \
Ctrl+y=Yank Alt+y=YankPop Escape,y=YankPop Alt+.=YankLastArg Alt+_=YankLastArg Escape,.=YankLastArg Escape,_=YankLastArg Ctrl+Alt+y=YankNthArg Escape,Ctrl+y=YankNthArg \
Alt+c=CapitalizeWord Escape,c=CapitalizeWord Alt+l=DowncaseWord Escape,l=DowncaseWord Alt+u=UpcaseWord Escape,u=UpcaseWord Ctrl+t=SwapCharacters \
Alt+r=RevertLine Escape,r=RevertLine Ctrl+_=Undo Ctrl+x,Ctrl+u=Undo \
LeftArrow=BackwardChar Ctrl+b=BackwardChar RightArrow=ForwardChar Ctrl+f=ForwardChar Alt+b=BackwardWord Escape,b=BackwardWord Alt+f=ForwardWord Escape,f=ForwardWord \
Home=BeginningOfLine Ctrl+a=BeginningOfLine End=EndOfLine Ctrl+e=EndOfLine \
UpArrow=PreviousHistory Ctrl+p=PreviousHistory DownArrow=NextHistory Ctrl+n=NextHistory Alt+<=BeginningOfHistory Alt+>=EndOfHistory Ctrl+r=ReverseSearchHistory Ctrl+s=ForwardSearchHistory \
Tab=Complete Ctrl+Spacebar=MenuComplete Alt+==PossibleCompletions F2=SwitchPredictionView F4=ShowFullPredictionTooltip \
Ctrl+l=ClearScreen PageDown=ScrollDisplayDown PageUp=ScrollDisplayUp Ctrl+PageDown=ScrollDisplayDownLine Ctrl+PageUp=ScrollDisplayUpLine Ctrl+Home=ScrollDisplayTop Ctrl+End=ScrollDisplayToCursor \
F1=ShowCommandHelp Alt+h=ShowParameterHelp Ctrl+Alt+?=ShowKeyBindings Alt+?=WhatIsKey Ctrl+x,Ctrl+e=ViEditVisually \
Ctrl+@=SetMark Ctrl+x,Ctrl+x=ExchangePointAndMark Shift+LeftArrow=SelectBackwardChar Shift+RightArrow=SelectForwardChar Shift+Home=SelectBackwardsLine Shift+End=SelectLine \
Alt+B=SelectBackwardWord Alt+F=SelectForwardWord Alt+a=SelectCommandArgument Ctrl+]=CharacterSearch Ctrl+Alt+]=CharacterSearchBackward";

/// Vi keys that work in both modes.
const VI_BOTH: &str = "\
Ctrl+g=Abort Shift+Enter=AddLine Ctrl+u=BackwardDeleteInput Ctrl+Home=BackwardDeleteInput Ctrl+End=ForwardDeleteInput Ctrl+Backspace=BackwardKillWord Ctrl+Delete=KillWord \
Ctrl+c=CancelLine Delete=DeleteChar Ctrl+v=Paste Ctrl+z=Undo Ctrl+y=Redo Ctrl+t=SwapCharacters Ctrl+d=ViAcceptLineOrExit \
Ctrl+LeftArrow=BackwardWord Ctrl+RightArrow=NextWord Home=BeginningOfLine Ctrl+]=GotoBrace LeftArrow=ViBackwardChar RightArrow=ViForwardChar \
UpArrow=PreviousHistory DownArrow=NextHistory Ctrl+r=ReverseSearchHistory Ctrl+s=ForwardSearchHistory Ctrl+Spacebar=PossibleCompletions Ctrl+l=ClearScreen \
F1=ShowCommandHelp Alt+h=ShowParameterHelp F3=CharacterSearch Shift+F3=CharacterSearchBackward";

const VI_INSERT: &str = "\
Enter=AcceptLine Backspace=BackwardDeleteChar End=EndOfLine Escape=ViCommandMode Tab=ViTabCompleteNext Shift+Tab=ViTabCompletePrevious \
F2=SwitchPredictionView F4=ShowFullPredictionTooltip Ctrl+Alt+?=ShowKeyBindings";

const VI_COMMAND: &str = "\
Enter=ViAcceptLine End=MoveToEndOfLine Backspace=ViBackwardChar Tab=TabCompleteNext Shift+Tab=TabCompletePrevious Ctrl+w=BackwardDeleteWord \
0=DigitArgument 1=DigitArgument 2=DigitArgument 3=DigitArgument 4=DigitArgument 5=DigitArgument 6=DigitArgument 7=DigitArgument 8=DigitArgument 9=DigitArgument \
h=ViBackwardChar l=ViForwardChar Spacebar=ViForwardChar w=ViNextWord W=ViNextGlob b=ViBackwardWord B=ViBackwardGlob e=NextWordEnd E=ViEndOfGlob \
$=MoveToEndOfLine ^=GotoFirstNonBlankOfLine _=GotoFirstNonBlankOfLine |=GotoColumn %=ViGotoBrace g,g=MoveToFirstLine G=MoveToLastLine \
f=SearchChar F=SearchCharBackward t=SearchCharWithBackoff T=SearchCharBackwardWithBackoff ;=RepeatLastCharSearch ,=RepeatLastCharSearchBackwards \
k=PreviousHistory -=PreviousHistory j=NextHistory +=NextHistory /=ViSearchHistoryBackward ?=SearchForward n=RepeatSearch N=RepeatSearchBackward \
i=ViInsertMode a=ViInsertWithAppend I=ViInsertAtBegining A=ViInsertAtEnd o=ViAppendLine O=ViInsertLine s=ViInsertWithDelete S=ViReplaceLine R=ViReplaceUntilEsc \
x=DeleteChar X=BackwardDeleteChar r=ReplaceCharInPlace ~=InvertCase J=ViJoinLines D=DeleteToEnd C=ViReplaceToEnd u=Undo U=UndoAll .=RepeatLastCommand #=PrependAndAccept v=ViEditVisually \
p=PasteAfter P=PasteBefore \
d,h=BackwardDeleteChar d,l=DeleteChar d,Spacebar=DeleteChar d,w=DeleteWord d,W=ViDeleteGlob d,b=BackwardDeleteWord d,B=ViBackwardDeleteGlob d,e=DeleteEndOfWord d,E=ViDeleteEndOfGlob \
d,d=DeleteLine d,_=DeleteLine d,0=BackwardDeleteLine d,^=DeleteLineToFirstChar d,$=DeleteToEnd d,G=DeleteEndOfBuffer d,g=ViDGChord d,j=DeleteNextLines d,k=DeletePreviousLines \
d,%=ViDeleteBrace d,f=ViDeleteToChar d,F=ViDeleteToCharBackward d,t=ViDeleteToBeforeChar d,T=ViDeleteToBeforeCharBackward d,i=ChordViTextObject \
c,h=BackwardReplaceChar c,l=ReplaceChar c,Spacebar=ReplaceChar c,w=ViReplaceWord c,W=ViReplaceGlob c,b=ViBackwardReplaceWord c,B=ViBackwardReplaceGlob c,e=ViReplaceEndOfWord c,E=ViReplaceEndOfGlob \
c,c=ViReplaceLine c,0=ViBackwardReplaceLine c,^=ViBackwardReplaceLineToFirstChar c,$=ViReplaceToEnd c,%=ViReplaceBrace \
c,f=ViReplaceToChar c,F=ViReplaceToCharBackward c,t=ViReplaceToBeforeChar c,T=ViReplaceToBeforeCharBackward c,i=ChordViTextObject \
y,h=ViYankLeft y,l=ViYankRight y,Spacebar=ViYankRight y,w=ViYankNextWord y,W=ViYankNextGlob y,b=ViYankPreviousWord y,B=ViYankPreviousGlob y,e=ViYankEndOfWord y,E=ViYankEndOfGlob \
y,y=ViYankLine y,0=ViYankBeginningOfLine y,^=ViYankToFirstChar y,$=ViYankToEndOfLine y,%=ViYankPercent";

fn table(lists: &[&str]) -> Bindings {
    let mut m = Bindings::default();
    for e in lists.iter().flat_map(|l| l.split_whitespace()) {
        // The key itself can be `=`.
        let (k, f) = e.rsplit_once('=').expect("binding");
        m.insert(parse_chord(k).expect("chord"), Action::Do(Func::parse(f).expect("function")));
    }
    m
}

/// Default bindings: insert mode (or the only mode) and Vi command mode.
pub fn defaults(mode: EditMode) -> (Bindings, Bindings) {
    match mode {
        EditMode::Windows => (table(&[WINDOWS, DIGITS]), Bindings::default()),
        EditMode::Emacs => (table(&[EMACS, DIGITS]), Bindings::default()),
        EditMode::Vi => (table(&[VI_BOTH, VI_INSERT]), table(&[VI_BOTH, VI_COMMAND])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_parse() {
        assert_eq!(defaults(EditMode::Windows).0.len(), 72);
        assert_eq!(defaults(EditMode::Emacs).0.len(), 98);
        let (i, c) = defaults(EditMode::Vi);
        assert_eq!(i.len() + c.len(), 195);
        assert_eq!(c[&parse_chord("d,w").unwrap()], Action::Do(Func::DeleteWord));
        assert_eq!(c[&parse_chord(",").unwrap()], Action::Do(Func::RepeatLastCharSearchBackwards));
    }

    #[test]
    fn rows_match_the_enum() {
        for (i, r) in ALL.iter().enumerate() {
            assert_eq!(r.0 as usize, i);
            assert_eq!(Func::parse(r.1), Some(r.0));
        }
    }
}
