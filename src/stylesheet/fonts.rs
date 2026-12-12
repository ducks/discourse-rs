//! The importer's font definitions (Stylesheet::Importer#font): the base
//! and heading fonts the site settings name, and JetBrains Mono for code,
//! from the discourse-fonts gem's table (0.0.20). Rails puts them in the
//! color definitions file.

/// `DiscourseFonts.fonts`, keyed as the gem keys them.
pub struct Font {
    pub key: &'static str,
    pub name: &'static str,
    pub stack: &'static str,
    pub feature_settings: Option<&'static str>,
    pub variation_settings: Option<&'static str>,
    pub variant_ligatures: Option<&'static str>,
    pub variants: &'static [Variant],
}

/// A font file and its @font-face descriptors.
pub struct Variant {
    pub filename: &'static str,
    pub weight: &'static str,
    pub font_display: Option<&'static str>,
    pub unicode_range: Option<&'static str>,
}

impl Variant {
    const fn new(filename: &'static str, weight: &'static str) -> Self {
        Variant {
            filename,
            weight,
            font_display: None,
            unicode_range: None,
        }
    }

    /// `inter_variants`: one of InterVariable-subsets.json's subsets.
    const fn inter(filename: &'static str, unicode_range: &'static str) -> Self {
        Variant {
            filename,
            weight: "100 900",
            font_display: Some("swap"),
            unicode_range: Some(unicode_range),
        }
    }
}

/// `DiscourseFonts.inter_variants`, in InterVariable-subsets.json's order.
const INTER_VARIANTS: &[Variant] = &[
    Variant::inter(
        "InterVariable-arrows.woff2",
        "U+2190,U+2192,U+2194-2199,U+21A9-21AA,U+21B0-21B1,U+21B3-21B5,U+21BA-21BB,U+21D0,U+21D2,U+21D4,U+21DE-21DF,U+21E4-21E5,U+21E7,U+21EA",
    ),
    Variant::inter(
        "InterVariable-symbols.woff2",
        "U+2460-2468,U+24B6-24CF,U+24EA,U+25A0-25A2,U+25AA,U+25B2-25B3,U+25B6-25B7,U+25BA-25BD,U+25C0-25C1,U+25C4-25C7,U+25CA-25CB,U+25CF,U+25E6,U+25EF,U+2600,U+2605-2606,U+263C,U+2661,U+2665,U+266A-266B,U+26A0,U+2713,U+2717,U+2756,U+2764,U+2780-2788,U+27F5-27FA",
    ),
    Variant::inter(
        "InterVariable-rest.woff2",
        "U+02CD,U+02D8-02D9,U+02DB,U+0E3F,U+2100-2101,U+2103,U+2105-2106,U+2109,U+2117,U+211E-2121,U+2126,U+212A-212B,U+212E,U+2132,U+213B,U+214D,U+2150-217F,U+2183-2186,U+2189,U+2202,U+2205-2206,U+220F,U+2211,U+221A,U+221E,U+222B,U+2236,U+2248,U+2260,U+2264-2265,U+2295-2298,U+2303-2305,U+2318,U+2325-2327,U+232B,U+2380,U+2387,U+238B,U+23CE-23CF,U+2423,U+27EF,U+2913,U+2A38,U+2B06,U+2B12-2B13,U+2B1C,U+2B24,U+2E18,U+A92E,U+1F12F-1F149,U+1F16A-1F16B,U+1F850,U+1F852",
    ),
    Variant::inter(
        "InterVariable-cyrillic-ext.woff2",
        "U+0460-052F,U+1C80-1C8A,U+20B4,U+2DE0-2DFF,U+A640-A69F,U+FE2E-FE2F",
    ),
    Variant::inter(
        "InterVariable-cyrillic.woff2",
        "U+0301,U+0400-045F,U+0490-0491,U+04B0-04B1,U+2116",
    ),
    Variant::inter("InterVariable-greek-ext.woff2", "U+1F00-1FFF"),
    Variant::inter(
        "InterVariable-greek.woff2",
        "U+0370-0377,U+037A-037F,U+0384-038A,U+038C,U+038E-03A1,U+03A3-03FF",
    ),
    Variant::inter(
        "InterVariable-vietnamese.woff2",
        "U+0102-0103,U+0110-0111,U+0128-0129,U+0168-0169,U+01A0-01A1,U+01AF-01B0,U+0300-0301,U+0303-0304,U+0308-0309,U+0323,U+0329,U+1EA0-1EF9,U+20AB",
    ),
    Variant::inter(
        "InterVariable-latin-ext.woff2",
        "U+0100-02BA,U+02BD-02C5,U+02C7-02CC,U+02CE-02D7,U+02DD-02FF,U+0304,U+0308,U+0329,U+1D00-1DBF,U+1E00-1E9F,U+1EF2-1EFF,U+2020,U+20A0-20AB,U+20AD-20C0,U+2113,U+2C60-2C7F,U+A720-A7FF",
    ),
    Variant::inter(
        "InterVariable-latin.woff2",
        "U+0000-00FF,U+0131,U+0152-0153,U+02BB-02BC,U+02C6,U+02DA,U+02DC,U+0304,U+0308,U+0329,U+2000-2071,U+2074-208E,U+2090-209C,U+20AC,U+2122,U+2191,U+2193,U+2212,U+2215,U+FEFF,U+FFFD",
    ),
];

/// `DiscourseFonts::VERSION`, on the font urls.
pub const VERSION: &str = "0.0.20";

pub const FONTS: &[Font] = &[
    Font {
        key: "arial",
        name: "Arial",
        stack: "Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[],
    },
    Font {
        key: "system",
        name: "System",
        stack: "system-ui, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[],
    },
    Font {
        key: "open_sans",
        name: "Open Sans",
        stack: "Open Sans, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("OpenSans-Regular.woff2", "400"),
            Variant::new("OpenSans-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "oxanium",
        name: "Oxanium",
        stack: "Oxanium, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("oxanium-regular.woff2", "400"),
            Variant::new("oxanium-bold.woff2", "700"),
        ],
    },
    Font {
        key: "roboto",
        name: "Roboto",
        stack: "Roboto, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Roboto-Regular.woff2", "400"),
            Variant::new("Roboto-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "lato",
        name: "Lato",
        stack: "Lato, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Lato-Regular.woff2", "400"),
            Variant::new("Lato-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "inter",
        name: "Inter",
        stack: "Inter, Arial, sans-serif",
        feature_settings: Some("'calt' 0"),
        variation_settings: None,
        variant_ligatures: None,
        variants: INTER_VARIANTS,
    },
    Font {
        key: "noto_sans_jp",
        name: "NotoSansJP",
        stack: "NotoSansJP, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("NotoSansJP-Regular.woff2", "400"),
            Variant::new("NotoSansJP-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "montserrat",
        name: "Montserrat",
        stack: "Montserrat, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Montserrat-Regular.woff2", "400"),
            Variant::new("Montserrat-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "roboto_condensed",
        name: "RobotoCondensed",
        stack: "RobotoCondensed, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("RobotoCondensed-Regular.woff2", "400"),
            Variant::new("RobotoCondensed-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "source_sans_pro",
        name: "SourceSansPro",
        stack: "SourceSansPro, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("SourceSansPro-Regular.woff2", "400"),
            Variant::new("SourceSansPro-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "oswald",
        name: "Oswald",
        stack: "Oswald, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Oswald-Regular.woff2", "400"),
            Variant::new("Oswald-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "raleway",
        name: "Raleway",
        stack: "Raleway, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Raleway-Regular.woff2", "400"),
            Variant::new("Raleway-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "roboto_mono",
        name: "RobotoMono",
        stack: "RobotoMono, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("RobotoMono-Regular.woff2", "400"),
            Variant::new("RobotoMono-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "poppins",
        name: "Poppins",
        stack: "Poppins, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Poppins-Regular.woff2", "400"),
            Variant::new("Poppins-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "noto_sans",
        name: "NotoSans",
        stack: "NotoSans, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("NotoSans-Regular.woff2", "400"),
            Variant::new("NotoSans-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "roboto_slab",
        name: "RobotoSlab",
        stack: "RobotoSlab, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("RobotoSlab-Regular.woff2", "400"),
            Variant::new("RobotoSlab-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "merriweather",
        name: "Merriweather",
        stack: "Merriweather, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Merriweather-Regular.woff2", "400"),
            Variant::new("Merriweather-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "ubuntu",
        name: "Ubuntu",
        stack: "Ubuntu, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Ubuntu-Regular.woff2", "400"),
            Variant::new("Ubuntu-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "pt_sans",
        name: "PTSans",
        stack: "PTSans, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("PTSans-Regular.woff2", "400"),
            Variant::new("PTSans-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "playfair_display",
        name: "PlayfairDisplay",
        stack: "PlayfairDisplay, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("PlayfairDisplay-Regular.woff2", "400"),
            Variant::new("PlayfairDisplay-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "nunito",
        name: "Nunito",
        stack: "Nunito, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Nunito-Regular.woff2", "400"),
            Variant::new("Nunito-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "lora",
        name: "Lora",
        stack: "Lora, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Lora-Regular.woff2", "400"),
            Variant::new("Lora-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "mukta",
        name: "Mukta",
        stack: "Mukta, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[
            Variant::new("Mukta-Regular.woff2", "400"),
            Variant::new("Mukta-Bold.woff2", "700"),
        ],
    },
    Font {
        key: "helvetica",
        name: "Helvetica",
        stack: "Helvetica, Arial, sans-serif",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: None,
        variants: &[],
    },
    Font {
        key: "jet_brains_mono",
        name: "JetBrains Mono",
        stack: "JetBrains Mono, Consolas, Monaco, monospace",
        feature_settings: None,
        variation_settings: None,
        variant_ligatures: Some("none"),
        variants: &[
            Variant::new("JetBrainsMono-Regular.woff2", "400"),
            Variant::new("JetBrainsMono-Bold.woff2", "700"),
        ],
    },
];

pub fn find(key: &str) -> Option<&'static Font> {
    FONTS.iter().find(|font| font.key == key)
}

/// `font_css`: a face per variant, the file under `fonts_dir`.
fn faces(font: &Font, fonts_dir: &str) -> String {
    font.variants
        .iter()
        .map(|v| {
            let mut face = format!(
                "@font-face {{\n  font-family: '{}';\n  src: url(\"{fonts_dir}/{}?v={VERSION}\") format(\"woff2\");\n  font-weight: {};",
                font.name, v.filename, v.weight
            );
            if let Some(display) = v.font_display {
                face.push_str(&format!("\n  font-display: {display};"));
            }
            if let Some(range) = v.unicode_range {
                face.push_str(&format!("\n  unicode-range: {range};"));
            }
            face.push_str("\n}\n");
            face
        })
        .collect()
}

/// `render_font_special_properties`
fn special_properties(font: &Font, elements: &str) -> String {
    let mut out = format!("{elements} {{\n");
    out.push_str(&format!(
        "  font-variation-settings: {};\n",
        font.variation_settings.unwrap_or("normal")
    ));
    out.push_str(&format!(
        "  font-feature-settings: {};\n",
        font.feature_settings.unwrap_or("normal")
    ));
    if let Some(ligatures) = font.variant_ligatures {
        out.push_str(&format!("  font-variant-ligatures: {ligatures};\n"));
    }
    out.push_str("}\n");
    out
}

/// `font`: the body font, the heading font and the monospace one.
pub fn css(base_font: &str, heading_font: &str, fonts_dir: &str) -> String {
    let mut out = String::new();
    if let Some(font) = find(base_font) {
        out.push_str(&faces(font, fonts_dir));
        out.push_str(&special_properties(font, "html"));
        out.push_str(&format!(":root {{\n  --font-family: {};\n}}\n", font.stack));
    }
    if let Some(font) = find(heading_font) {
        // A heading font that is the body font shares its faces (47fd0174223).
        if heading_font != base_font {
            out.push_str(&faces(font, fonts_dir));
        }
        out.push_str(&special_properties(font, "h1, h2, h3, h4, h5, h6"));
        out.push_str(&format!(
            ":root {{\n  --heading-font-family: {};\n}}\n",
            font.stack
        ));
    }
    let mono = find("jet_brains_mono").expect("the gem has JetBrains Mono");
    out.push_str(&faces(mono, fonts_dir));
    out.push_str(&special_properties(mono, "html"));
    out.push_str(&format!(
        ":root {{\n  --d-font-family--monospace: {};\n}}\n",
        mono.stack
    ));
    out
}

/// The system font's faces in the wizard stylesheet: its preview canvases
/// need explicit @font-face rules, so `wizard_fonts` gives it local ones.
const SYSTEM_FACES: [(&str, &str); 2] = [
    (
        "local(\".SFNS-Regular\"), local(\".SFNSText-Regular\"), local(\".HelveticaNeueDeskInterface-Regular\"), local(\".LucidaGrandeUI\"), local(\"Segoe UI\"), local(\"Ubuntu\"), local(\"Roboto-Regular\"), local(\"DroidSans\"), local(\"Tahoma\")",
        "400",
    ),
    (
        "local(\".SFNS-Bold\"), local(\".SFNSText-Bold\"), local(\".HelveticaNeueDeskInterface-Bold\"), local(\".LucidaGrandeUI\"), local(\"Segoe UI Bold\"), local(\"Ubuntu Bold\"), local(\"Roboto-Bold\"), local(\"DroidSans-Bold\"), local(\"Tahoma Bold\")",
        "700",
    ),
];

/// `wizard_fonts`, what Rails appends to the wizard stylesheet (served to
/// admins on every page): each font's faces, its `.body-font-*` and
/// `.heading-font-*` classes (the admin's font pickers draw each choice in
/// its own font) and `render_wizard_font_special_properties`.
pub fn wizard_css(fonts_dir: &str) -> String {
    let mut out = String::new();
    for font in FONTS {
        if font.key == "system" {
            for (src, weight) in SYSTEM_FACES {
                out.push_str(&format!(
                    "@font-face {{\n  font-family: '{}';\n  src: {src};\n  font-weight: {weight};\n}}\n",
                    font.name
                ));
            }
        } else {
            out.push_str(&faces(font, fonts_dir));
        }
        let class = font.key.replace('_', "-");
        out.push_str(&format!(
            ".body-font-{class} {{\n  font-family: {stack};\n}}\n.heading-font-{class} {{\n  font-family: {stack};\n}}\n",
            stack = font.stack
        ));
        out.push_str(&special_properties(
            font,
            &format!(
                ".wizard-container-heading-font-{key} h1, .wizard-container-heading-font-{key} h2, .wizard-container-heading-font-{key} h3, .wizard-container-heading-font-{key} h4, .wizard-container-heading-font-{key} h5, .wizard-container-heading-font-{key} h6",
                key = font.key
            ),
        ));
        out.push_str(&special_properties(
            font,
            &format!(".wizard-container-body-font-{}", font.key),
        ));
    }
    out
}

/// Whether `file` is one of the gem's font files (a variant of a font).
pub fn is_font_file(file: &str) -> bool {
    FONTS
        .iter()
        .any(|font| font.variants.iter().any(|v| v.filename == file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wizard_fonts_name_each_font_in_its_own_class() {
        let css = wizard_css("http://h/fonts");
        assert!(
            css.contains(".body-font-open-sans {\n  font-family: Open Sans, Arial, sans-serif;\n}")
        );
        assert!(css.contains(
            ".heading-font-roboto-slab {\n  font-family: RobotoSlab, Arial, sans-serif;\n}"
        ));
        assert!(css.contains(
            "@font-face {\n  font-family: 'Oxanium';\n  src: url(\"http://h/fonts/oxanium-regular.woff2?v=0.0.20\") format(\"woff2\");\n  font-weight: 400;\n}"
        ));
        assert!(css.contains("font-family: 'System';\n  src: local(\".SFNS-Regular\")"));
        assert!(css.contains(
            ".wizard-container-body-font-jet_brains_mono {\n  font-variation-settings: normal;\n  font-feature-settings: normal;\n  font-variant-ligatures: none;\n}"
        ));
        // A font without files (Arial) gets its classes and no face.
        assert!(css.contains(".body-font-arial {"));
        assert!(!css.contains("font-family: 'Arial'"));
    }

    #[test]
    fn only_the_gems_font_files_are_fonts() {
        assert!(is_font_file("Lato-Bold.woff2"));
        assert!(!is_font_file("../Lato-Bold.woff2"));
        assert!(!is_font_file("lato-bold.woff2"));
    }
}
