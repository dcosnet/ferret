//! Live integration test: the real system font scan must make egui able to
//! shape scripts its built-in fonts don't cover. Runs against the host's
//! font directories — passes passively when none of the candidate fonts
//! exist (bare CI container).

use egui::{Context, FontId};

fn shapeable(ctx: &Context, sample: &str) -> bool {
    ctx.fonts(|f| f.has_glyphs(&FontId::proportional(12.0), sample))
}

#[test]
fn system_fallbacks_cover_non_latin_scripts() {
    let ctx = Context::default();
    // egui only materializes fonts during a run pass.
    let _ = ctx.run(Default::default(), |_| {});
    let before = shapeable(&ctx, "映画面");

    let installed = player_ui::fonts::install(&ctx);
    let _ = ctx.run(Default::default(), |_| {});

    let checks = [
        ("映画面", "CJK"),
        ("العربية", "Arabic"),
        ("ภาษาไทย", "Thai"),
    ];
    let mut covered = 0;
    for (sample, name) in checks {
        let ok = shapeable(&ctx, sample);
        println!("{name}: has_glyphs={ok} (coverable before install: {before})");
        covered += ok as usize;
    }
    println!("installed fallback fonts: {installed}");
    if installed > 0 {
        assert!(
            covered >= 1,
            "fallback fonts were installed but non-Latin text still has no glyphs"
        );
    }
}
