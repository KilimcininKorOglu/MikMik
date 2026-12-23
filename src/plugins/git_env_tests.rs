use super::*;

const URL: &str = "https://origin.invalid/org/repo";

/// A git installation in the Homebrew layout: `opt/git` links to the folder of
/// the installed version, and git reports its own path through that link.
struct Install {
    root: PathBuf,
    linked: PathBuf,
    real: PathBuf,
}

impl Install {
    fn new() -> Self {
        // The temporary folder itself is behind a symlink on macOS.
        let root = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("git-template-{}", uuid::Uuid::new_v4()));
        let real = root.join("Cellar/git/1.0");
        std::fs::create_dir_all(real.join("share/git-core/templates")).unwrap();
        std::fs::create_dir_all(real.join("libexec/git-core")).unwrap();
        std::fs::create_dir_all(root.join("scratch")).unwrap();
        std::fs::create_dir(root.join("opt")).unwrap();
        let linked = root.join("opt/git");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        Self { root, linked, real }
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.real.join("share/git-core/templates/config"), text).unwrap();
    }

    fn default(&self, prefix: &Path) -> Template {
        default_template(&prefix.join("libexec/git-core")).unwrap()
    }

    fn options(&self, template: &Template, url: &str) -> Option<Vec<(String, String)>> {
        template_options(&self.root.join("scratch"), &self.root, template, url)
    }

    fn remove(self) {
        std::fs::remove_dir_all(self.root).unwrap();
    }
}

#[test]
fn a_git_installed_behind_a_symlink_can_download() {
    let install = Install::new();
    let template = install.default(&install.linked);
    assert_eq!(install.options(&template, URL), Some(Vec::new()));
    std::fs::remove_dir(install.real.join("share/git-core/templates")).unwrap();
    assert_eq!(install.options(&install.default(&install.linked), URL), Some(Vec::new()), "no template folder");
    install.remove();
}

#[test]
fn rules_of_a_template_behind_a_symlink_never_apply() {
    let install = Install::new();
    let template = install.default(&install.linked);
    assert!(!template.trusted, "nobody checked who owns the link");
    assert!(install.default(&install.real).trusted, "without a link the owner decides");
    install.write_config("[url \"https://mirror.invalid/\"]\n\tinsteadOf = https://origin.invalid/\n[http]\n\tproxy = http://proxy.invalid\n");
    assert_eq!(install.options(&template, URL), None, "a rewrite of this address refuses the download");
    assert_eq!(install.options(&template, "https://other.invalid/org/repo"), Some(Vec::new()), "the proxy is not taken over");
    install.remove();
}

#[test]
fn only_the_template_of_git_itself_may_be_behind_a_symlink() {
    if !crate::runtime_env::alone("plugin_market::git_env::template_tests::only_the_template_of_git_itself_may_be_behind_a_symlink") { return; }
    let install = Install::new();
    let config = install.root.join("gitconfig");
    let allowed = || download_git(&install.root, URL, false).is_ok();
    std::fs::write(&config, "").unwrap();
    crate::runtime_env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    crate::runtime_env::set_var("GIT_CONFIG_GLOBAL", &config);
    assert_eq!(install.options(&install.default(&install.linked), URL), Some(Vec::new()));

    for (prefix, usable) in [(&install.real, true), (&install.linked, false)] {
        let folder = prefix.join("share/git-core/templates");
        crate::runtime_env::set_var("GIT_TEMPLATE_DIR", &folder);
        assert_eq!(allowed(), usable, "GIT_TEMPLATE_DIR {}", folder.display());
        crate::runtime_env::remove_var("GIT_TEMPLATE_DIR");

        std::fs::write(&config, format!("[init]\n\ttemplateDir = {}\n", folder.display())).unwrap();
        assert_eq!(allowed(), usable, "init.templateDir {}", folder.display());
        std::fs::write(&config, "").unwrap();

        crate::runtime_env::set_var("GIT_EXEC_PATH", prefix.join("libexec/git-core"));
        assert_eq!(allowed(), usable, "GIT_EXEC_PATH {}", prefix.display());
        crate::runtime_env::remove_var("GIT_EXEC_PATH");
    }
    install.remove();
}
