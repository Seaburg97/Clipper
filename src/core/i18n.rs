/// Defines the `I18nKey` enum and its `text()` / `fmt()` methods.
///
/// Usage in `i18n_keys.rs`:
/// ```ignore
/// define_i18n! {
///     key_name: "中文",
/// }
/// ```
///
/// Then use: `I18nKey::KeyName.text()`
#[macro_export]
macro_rules! define_i18n {
    ($($key:ident: $zh:literal),* $(,)?) => {
        /// Every user-visible string key — compile-time safe.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[allow(dead_code)]
        pub enum I18nKey {
            $($key,)*
        }

        impl I18nKey {
            /// Look up the Chinese interface text.
            /// Returns `&'static str` — zero allocation.
            pub fn text(self) -> &'static str {
                match self { $(I18nKey::$key => $zh,)* }
            }
            /// Format with positional placeholders: `{0}`, `{1}`, …
            /// Allocates a `String` only when args are provided.
            pub fn fmt(self, args: &[&str]) -> String {
                let tmpl = self.text();
                if args.is_empty() {
                    return tmpl.to_string();
                }
                let mut result = tmpl.to_string();
                for (i, arg) in args.iter().enumerate() {
                    result = result.replace(&format!("{{{i}}}"), arg);
                }
                result
            }
        }
    };
}
