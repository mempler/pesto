use self::SyntaxKind::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[allow(non_camel_case_types)]
#[repr(u16)]
pub enum SyntaxKind {
    // Tokens.
    ERROR,
    EOF,
    COMMENT,
    NEWLINE,
    WHITESPACE,
    INDENT,
    DEDENT,
    IDENT,
    INT,
    FLOAT,
    STRING,
    BYTES,
    TRUE,
    FALSE,
    NONE,
    AND,
    BREAK,
    CONTINUE,
    DEF,
    ELIF,
    ELSE,
    FOR,
    IF,
    IN,
    LAMBDA,
    LOAD,
    NOT,
    OR,
    PASS,
    RETURN,
    AS,
    ASSERT,
    ASYNC,
    AWAIT,
    CLASS,
    DEL,
    EXCEPT,
    FINALLY,
    FROM,
    GLOBAL,
    IGNORE,
    IMPORT,
    IS,
    NONLOCAL,
    RAISE,
    TRY,
    WHILE,
    WITH,
    YIELD,
    PLUS,
    MINUS,
    STAR,
    SLASH,
    SLASH_SLASH,
    MOD,
    STAR_STAR,
    TILDE,
    AMPERSAND,
    BAR,
    CARET,
    LT_LT,
    GT_GT,
    DOT,
    COMMA,
    EQ,
    SEMI,
    COLON,
    OPEN_PAREN,
    CLOSE_PAREN,
    OPEN_BRACK,
    CLOSE_BRACK,
    OPEN_BRACE,
    CLOSE_BRACE,
    LT,
    GT,
    GE,
    LE,
    EQ_EQ,
    BANG,
    BANG_EQ,
    PLUS_EQ,
    MINUS_EQ,
    STAR_EQ,
    SLASH_EQ,
    SLASH_SLASH_EQ,
    MOD_EQ,
    AMPERSAND_EQ,
    BAR_EQ,
    CARET_EQ,
    LT_LT_EQ,
    GT_GT_EQ,
    ARROW,
    ELLIPSIS,

    // Expressions.
    NAME,
    NAME_REF,
    LITERAL_EXPR,
    IF_EXPR,
    UNARY_EXPR,
    BINARY_EXPR,
    LAMBDA_EXPR,
    LIST_EXPR,
    LIST_COMP,
    DICT_EXPR,
    DICT_COMP,
    TUPLE_EXPR,
    PAREN_EXPR,
    DOT_EXPR,
    CALL_EXPR,
    INDEX_EXPR,
    SLICE_EXPR,

    // Statements.
    DEF_STMT,
    IF_STMT,
    FOR_STMT,
    RETURN_STMT,
    BREAK_STMT,
    CONTINUE_STMT,
    PASS_STMT,
    ASSIGN_STMT,
    LOAD_STMT,

    // Types.
    NONE_TYPE,
    UNION_TYPE,    // int | None
    ELLIPSIS_TYPE, // ...

    PATH_TYPE,         // tuple[int, int, string], java_common.JavaRuntimeInfo
    GENERIC_ARGUMENTS, // [int, int, string] in the type above
    PATH_SEGMENT,

    IGNORE_TYPE,
    FUNCTION_TYPE,              // e.g. (int, int) -> int
    PARAMETER_TYPES,            // the (int, int) in the signature above
    SIMPLE_PARAMETER_TYPE,      // int
    ARGS_LIST_PARAMETER_TYPE,   // *int
    KWARGS_DICT_PARAMETER_TYPE, // **int

    TYPE_COMMENT,
    TYPE_COMMENT_PREFIX,
    TYPE_COMMENT_BODY,
    TYPE_LIST,

    ARGUMENTS,
    SIMPLE_ARGUMENT,        // f(x)
    KEYWORD_ARGUMENT,       // f(kwarg=x)
    UNPACKED_LIST_ARGUMENT, // f(*x)
    UNPACKED_DICT_ARGUMENT, // f(**x)

    PARAMETERS,
    SIMPLE_PARAMETER,      // def f(x, y="default")
    ARGS_LIST_PARAMETER,   // def f(*, *args)
    KWARGS_DICT_PARAMETER, // def f(**kwargs)

    SUITE,
    LOOP_VARIABLES,
    COMP_CLAUSE_FOR,
    COMP_CLAUSE_IF,
    DICT_ENTRY,

    LOAD_MODULE,
    DIRECT_LOAD_ITEM,
    ALIASED_LOAD_ITEM,

    MODULE,
}

#[macro_export]
macro_rules! T {
    [ident] => { $ crate :: SyntaxKind :: IDENT };
    ['('] => { $ crate :: SyntaxKind :: OPEN_PAREN };
    [')'] => { $ crate :: SyntaxKind :: CLOSE_PAREN };
    ['['] => { $ crate :: SyntaxKind :: OPEN_BRACK };
    [']'] => { $ crate :: SyntaxKind :: CLOSE_BRACK };
    ['{'] => { $ crate :: SyntaxKind :: OPEN_BRACE };
    ['}'] => { $ crate :: SyntaxKind :: CLOSE_BRACE };
    [if] => { $ crate :: SyntaxKind :: IF };
    [elif] => { $ crate :: SyntaxKind :: ELIF };
    [else] => { $ crate :: SyntaxKind :: ELSE };
    [+] => { $ crate :: SyntaxKind :: PLUS };
    [-] => { $ crate :: SyntaxKind :: MINUS };
    [~] => { $ crate :: SyntaxKind :: TILDE };
    [not] => { $ crate :: SyntaxKind :: NOT };
    [lambda] => { $ crate :: SyntaxKind :: LAMBDA };
    [return] => { $ crate :: SyntaxKind :: RETURN };
    [break] => { $ crate :: SyntaxKind :: BREAK };
    [continue] => { $ crate :: SyntaxKind :: CONTINUE };
    [pass] => { $ crate :: SyntaxKind :: PASS };
    [load] => { $ crate :: SyntaxKind :: LOAD };
    [def] => { $ crate :: SyntaxKind :: DEF };
    [for] => { $ crate :: SyntaxKind :: FOR };
    ['\n'] => { $ crate :: SyntaxKind :: NEWLINE };
    [;] => { $ crate :: SyntaxKind :: SEMI };
    [or] => { $ crate :: SyntaxKind :: OR };
    [and] => { $ crate :: SyntaxKind :: AND };
    [==] => { $ crate :: SyntaxKind :: EQ_EQ };
    [!=] => { $ crate :: SyntaxKind :: BANG_EQ };
    [<] => { $ crate :: SyntaxKind :: LT };
    [>] => { $ crate :: SyntaxKind :: GT };
    [<=] => { $ crate :: SyntaxKind :: LE };
    [>=] => { $ crate :: SyntaxKind :: GE };
    [in] => { $ crate :: SyntaxKind :: IN };
    [|] => { $ crate :: SyntaxKind :: BAR };
    [^] => { $ crate :: SyntaxKind :: CARET };
    [&] => { $ crate :: SyntaxKind :: AMPERSAND };
    [<<] => { $ crate :: SyntaxKind :: LT_LT };
    [>>] => { $ crate :: SyntaxKind :: GT_GT };
    [*] => { $ crate :: SyntaxKind :: STAR };
    [**] => { $ crate :: SyntaxKind :: STAR_STAR };
    [/] => { $ crate :: SyntaxKind :: SLASH };
    ["//"] => { $ crate :: SyntaxKind :: SLASH_SLASH };
    [%] => { $ crate :: SyntaxKind :: MOD };
    [True] => { $ crate :: SyntaxKind :: TRUE };
    [False] => { $ crate :: SyntaxKind :: FALSE };
    [None] => { $ crate :: SyntaxKind :: NONE };
    [.] => { $ crate :: SyntaxKind :: DOT };
    [,] => { $ crate :: SyntaxKind :: COMMA };
    [=] => { $ crate :: SyntaxKind :: EQ };
    [+=] => { $ crate :: SyntaxKind :: PLUS_EQ };
    [-=] => { $ crate :: SyntaxKind :: MINUS_EQ };
    [*=] => { $ crate :: SyntaxKind :: STAR_EQ };
    [/=] => { $ crate :: SyntaxKind :: SLASH_EQ };
    ["//="] => { $ crate :: SyntaxKind :: SLASH_SLASH_EQ };
    [%=] => { $ crate :: SyntaxKind :: MOD_EQ };
    [&=] => { $ crate :: SyntaxKind :: AMPERSAND_EQ };
    [|=] => { $ crate :: SyntaxKind :: BAR_EQ };
    [^=] => { $ crate :: SyntaxKind :: CARET_EQ };
    [<<=] => { $ crate :: SyntaxKind :: LT_LT_EQ };
    [>>=] => { $ crate :: SyntaxKind :: GT_GT_EQ };
    [:] => { $ crate :: SyntaxKind :: COLON };
    [ignore] => { $ crate :: SyntaxKind :: IGNORE };
}

impl SyntaxKind {
    pub fn is_trivia_token(&self) -> bool {
        matches!(*self, WHITESPACE | COMMENT)
    }

    pub fn is_keyword(&self) -> bool {
        matches!(
            *self,
            AND | BREAK
                | CONTINUE
                | DEF
                | ELIF
                | ELSE
                | FOR
                | IF
                | IN
                | LAMBDA
                | LOAD
                | NOT
                | OR
                | PASS
                | RETURN
        )
    }
}

impl From<pesto_lexer::TokenKind> for SyntaxKind {
    fn from(value: pesto_lexer::TokenKind) -> Self {
        match value {
            pesto_lexer::TokenKind::Comment => COMMENT,
            pesto_lexer::TokenKind::Newline => NEWLINE,
            pesto_lexer::TokenKind::Whitespace => WHITESPACE,
            pesto_lexer::TokenKind::Indent => INDENT,
            pesto_lexer::TokenKind::Dedent { .. } => DEDENT,
            pesto_lexer::TokenKind::Ident => IDENT,
            pesto_lexer::TokenKind::Literal { kind } => match kind {
                pesto_lexer::LiteralKind::Int { .. } => INT,
                pesto_lexer::LiteralKind::Float { .. } => FLOAT,
                pesto_lexer::LiteralKind::Str { .. } => STRING,
                pesto_lexer::LiteralKind::RawStr { .. } => STRING,
                pesto_lexer::LiteralKind::ByteStr { .. } => BYTES,
                pesto_lexer::LiteralKind::RawByteStr { .. } => BYTES,
            },
            pesto_lexer::TokenKind::And => AND,
            pesto_lexer::TokenKind::Break => BREAK,
            pesto_lexer::TokenKind::Continue => CONTINUE,
            pesto_lexer::TokenKind::Def => DEF,
            pesto_lexer::TokenKind::Elif => ELIF,
            pesto_lexer::TokenKind::Else => ELSE,
            pesto_lexer::TokenKind::False => FALSE,
            pesto_lexer::TokenKind::For => FOR,
            pesto_lexer::TokenKind::If => IF,
            pesto_lexer::TokenKind::In => IN,
            pesto_lexer::TokenKind::Lambda => LAMBDA,
            pesto_lexer::TokenKind::Load => LOAD,
            pesto_lexer::TokenKind::NoneKw => NONE,
            pesto_lexer::TokenKind::Not => NOT,
            pesto_lexer::TokenKind::Or => OR,
            pesto_lexer::TokenKind::Pass => PASS,
            pesto_lexer::TokenKind::Return => RETURN,
            pesto_lexer::TokenKind::True => TRUE,
            pesto_lexer::TokenKind::As => AS,
            pesto_lexer::TokenKind::Assert => ASSERT,
            pesto_lexer::TokenKind::Async => ASYNC,
            pesto_lexer::TokenKind::Await => AWAIT,
            pesto_lexer::TokenKind::Class => CLASS,
            pesto_lexer::TokenKind::Del => DEL,
            pesto_lexer::TokenKind::Except => EXCEPT,
            pesto_lexer::TokenKind::Finally => FINALLY,
            pesto_lexer::TokenKind::From => FROM,
            pesto_lexer::TokenKind::Global => GLOBAL,
            pesto_lexer::TokenKind::Ignore => IGNORE,
            pesto_lexer::TokenKind::Import => IMPORT,
            pesto_lexer::TokenKind::Is => IS,
            pesto_lexer::TokenKind::Nonlocal => NONLOCAL,
            pesto_lexer::TokenKind::Raise => RAISE,
            pesto_lexer::TokenKind::Try => TRY,
            pesto_lexer::TokenKind::While => WHILE,
            pesto_lexer::TokenKind::With => WITH,
            pesto_lexer::TokenKind::Yield => YIELD,
            pesto_lexer::TokenKind::Plus => PLUS,
            pesto_lexer::TokenKind::Minus => MINUS,
            pesto_lexer::TokenKind::Star => STAR,
            pesto_lexer::TokenKind::Slash => SLASH,
            pesto_lexer::TokenKind::SlashSlash => SLASH_SLASH,
            pesto_lexer::TokenKind::Mod => MOD,
            pesto_lexer::TokenKind::StarStar => STAR_STAR,
            pesto_lexer::TokenKind::Tilde => TILDE,
            pesto_lexer::TokenKind::Ampersand => AMPERSAND,
            pesto_lexer::TokenKind::Bar => BAR,
            pesto_lexer::TokenKind::Caret => CARET,
            pesto_lexer::TokenKind::LtLt => LT_LT,
            pesto_lexer::TokenKind::GtGt => GT_GT,
            pesto_lexer::TokenKind::Dot => DOT,
            pesto_lexer::TokenKind::Comma => COMMA,
            pesto_lexer::TokenKind::Eq => EQ,
            pesto_lexer::TokenKind::Semi => SEMI,
            pesto_lexer::TokenKind::Colon => COLON,
            pesto_lexer::TokenKind::OpenParen => OPEN_PAREN,
            pesto_lexer::TokenKind::CloseParen => CLOSE_PAREN,
            pesto_lexer::TokenKind::OpenBrack => OPEN_BRACK,
            pesto_lexer::TokenKind::CloseBrack => CLOSE_BRACK,
            pesto_lexer::TokenKind::OpenBrace => OPEN_BRACE,
            pesto_lexer::TokenKind::CloseBrace => CLOSE_BRACE,
            pesto_lexer::TokenKind::Lt => LT,
            pesto_lexer::TokenKind::Gt => GT,
            pesto_lexer::TokenKind::Ge => GE,
            pesto_lexer::TokenKind::Le => LE,
            pesto_lexer::TokenKind::EqEq => EQ_EQ,
            pesto_lexer::TokenKind::Bang => BANG,
            pesto_lexer::TokenKind::BangEq => BANG_EQ,
            pesto_lexer::TokenKind::PlusEq => PLUS_EQ,
            pesto_lexer::TokenKind::MinusEq => MINUS_EQ,
            pesto_lexer::TokenKind::StarEq => STAR_EQ,
            pesto_lexer::TokenKind::SlashEq => SLASH_EQ,
            pesto_lexer::TokenKind::SlashSlashEq => SLASH_SLASH_EQ,
            pesto_lexer::TokenKind::ModEq => MOD_EQ,
            pesto_lexer::TokenKind::AmpersandEq => AMPERSAND_EQ,
            pesto_lexer::TokenKind::BarEq => BAR_EQ,
            pesto_lexer::TokenKind::CaretEq => CARET_EQ,
            pesto_lexer::TokenKind::LtLtEq => LT_LT_EQ,
            pesto_lexer::TokenKind::GtGtEq => GT_GT_EQ,
            pesto_lexer::TokenKind::Arrow => ARROW,
            pesto_lexer::TokenKind::Ellipsis => ELLIPSIS,
            pesto_lexer::TokenKind::Unknown => ERROR,
            pesto_lexer::TokenKind::Eof => EOF,
        }
    }
}

impl From<u16> for SyntaxKind {
    #[inline]
    fn from(value: u16) -> Self {
        assert!(value <= MODULE as u16);
        // SAFETY: `SyntaxKind` is `#[repr(u16)]` with contiguous discriminants
        // from 0 (`ERROR`) through `MODULE`, and the assertion above checks the bound.
        unsafe { std::mem::transmute(value) }
    }
}

impl From<SyntaxKind> for u16 {
    #[inline]
    fn from(kind: SyntaxKind) -> Self {
        kind as Self
    }
}

/// A bitset of `SyntaxKind`s. Only `SyntaxKind`s corresponding to lexer tokens should be added to a `SyntaxKindSet`.
#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SyntaxKindSet(u128);

impl SyntaxKindSet {
    pub(crate) const fn new(kinds: &[SyntaxKind]) -> Self {
        let mut inner = 0;
        let mut i = 0;
        while i < kinds.len() {
            inner |= 1 << kinds[i] as u16;
            i += 1;
        }
        Self(inner)
    }

    pub(crate) const fn contains(&self, kind: SyntaxKind) -> bool {
        self.0 & 1 << kind as usize > 0
    }

    pub(crate) const fn union(&self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}
