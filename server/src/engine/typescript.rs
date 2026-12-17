//! Shared TypeScript transform for the native and WASI engines.

use swc_core::common::{
    GLOBALS, Globals, Mark, SourceMap, comments::SingleThreadedComments, sync::Lrc,
};
use swc_core::ecma::codegen::{Emitter, text_writer::JsWriter};
use swc_core::ecma::parser::{Parser, StringInput, Syntax, TsSyntax, lexer::Lexer};
use swc_core::ecma::transforms::base::{fixer::fixer, hygiene::hygiene, resolver};
use swc_core::ecma::transforms::typescript::strip;
use swc_core::ecma::visit::swc_ecma_ast::Pass;

/// Remove TypeScript annotations without type-checking the input.
pub fn strip_typescript_types(code: &str) -> Result<String, String> {
    let cm: Lrc<SourceMap> = Default::default();

    let fm = cm.new_source_file(swc_core::common::FileName::Anon.into(), code.to_string());

    let comments = SingleThreadedComments::default();

    let lexer = Lexer::new(
        // JSX/TSX is intentionally disabled: the pipeline only strips TypeScript
        // types and does not transform JSX, so accepting JSX would emit code that
        // V8 rejects at runtime. Disabling tsx also re-enables `<T>value` type
        // assertions, which are ambiguous with JSX when tsx is on.
        Syntax::Typescript(TsSyntax {
            tsx: false,
            ..Default::default()
        }),
        Default::default(),
        StringInput::from(&*fm),
        Some(&comments),
    );

    let mut parser = Parser::new_from(lexer);

    let mut program = parser
        .parse_program()
        .map_err(|e| format!("TypeScript parse error: {:?}", e))?;

    // Report non-fatal parse errors but don't fail on them
    for e in parser.take_errors() {
        tracing::warn!("TypeScript parse warning: {:?}", e);
    }

    let globals = Globals::default();
    GLOBALS.set(&globals, || {
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();

        // Conduct identifier scope analysis
        resolver(unresolved_mark, top_level_mark, true).process(&mut program);

        // Remove typescript types
        strip(unresolved_mark, top_level_mark).process(&mut program);

        // Fix up any identifiers with the same name, but different contexts
        hygiene().process(&mut program);

        // Ensure that we have enough parenthesis
        fixer(Some(&comments)).process(&mut program);

        let mut buf = vec![];
        {
            let mut emitter = Emitter {
                cfg: swc_core::ecma::codegen::Config::default(),
                cm: cm.clone(),
                comments: Some(&comments),
                wr: JsWriter::new(cm.clone(), "\n", &mut buf, None),
            };

            emitter
                .emit_program(&program)
                .map_err(|e| format!("Failed to emit JavaScript: {:?}", e))?;
        }

        String::from_utf8(buf).map_err(|e| format!("Non-UTF8 output: {}", e))
    })
}
