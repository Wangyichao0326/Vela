//! Known extensionless filenames and whitelisted extension lookup.

use super::extensions_a_l::EXTENSIONS_A_L;
use super::extensions_m_z::EXTENSIONS_M_Z;

const KNOWN_FILENAMES: &[&str] = &[
    ".babelrc",
    ".bashrc",
    ".browserslistrc",
    ".clang-format",
    ".clang-tidy",
    ".dockerignore",
    ".editorconfig",
    ".env",
    ".eslintignore",
    ".eslintrc",
    ".gitattributes",
    ".gitignore",
    ".gitmodules",
    ".htaccess",
    ".mailmap",
    ".npmignore",
    ".prettierignore",
    ".prettierrc",
    ".profile",
    ".stylelintrc",
    ".zshrc",
    "AUTHORS",
    "BUILD",
    "BUILD.bazel",
    "Brewfile",
    "CHANGELOG",
    "CONTRIBUTING",
    "COPYING",
    "Dockerfile",
    "Gemfile",
    "Jenkinsfile",
    "Justfile",
    "LICENSE",
    "MODULE.bazel",
    "Makefile",
    "NOTICE",
    "Procfile",
    "README",
    "Rakefile",
    "Vagrantfile",
    "WORKSPACE",
    "gradlew",
    "mvnw",
];

pub(super) fn is_known_filename(basename: &str) -> bool {
    KNOWN_FILENAMES.binary_search(&basename).is_ok()
}

pub(super) fn is_whitelisted_extension(ext: &str) -> bool {
    if ext.is_empty() || ext.len() > 16 || !ext.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 16];
    for (dst, &src) in buf.iter_mut().zip(ext.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..ext.len()]).unwrap_or("");
    EXTENSIONS_A_L.binary_search(&lower).is_ok() || EXTENSIONS_M_Z.binary_search(&lower).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_and_filename_whitelists_are_sorted_and_normalized() {
        assert!(KNOWN_FILENAMES.windows(2).all(|w| w[0] < w[1]));
        assert!(EXTENSIONS_A_L.windows(2).all(|w| w[0] < w[1]));
        assert!(EXTENSIONS_M_Z.windows(2).all(|w| w[0] < w[1]));
        assert!(EXTENSIONS_A_L.last() < EXTENSIONS_M_Z.first());
        for ext in EXTENSIONS_A_L.iter().chain(EXTENSIONS_M_Z.iter()) {
            assert!(!ext.is_empty() && ext.len() <= 16, "{ext}");
            assert!(
                ext.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()),
                "{ext}"
            );
        }
    }
}
