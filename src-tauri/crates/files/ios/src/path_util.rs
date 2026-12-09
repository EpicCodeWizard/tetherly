//! POSIX backend paths ('/' separators, '/' is the device root). The volume DLL
//! has its own copy with the same rules.

pub fn normalize_backend(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 1);
    out.push('/');
    let mut last_slash = true;
    for c in path.chars() {
        let c = if c == '\\' { '/' } else { c };
        if c == '/' {
            if !last_slash {
                out.push('/');
            }
            last_slash = true;
        } else {
            out.push(c);
            last_slash = false;
        }
    }
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

pub fn join_backend(dir: &str, name: &str) -> String {
    let base = normalize_backend(dir);
    if base == "/" {
        normalize_backend(&format!("/{name}"))
    } else {
        normalize_backend(&format!("{base}/{name}"))
    }
}

pub fn backend_leaf(path: &str) -> String {
    let p = normalize_backend(path);
    if p == "/" {
        return String::new();
    }
    p[p.rfind('/').unwrap() + 1..].to_string()
}

pub fn backend_parent(path: &str) -> String {
    let p = normalize_backend(path);
    match p.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => p[..i].to_string(),
    }
}

/// "/a/b" -> "a\\b", "/" -> "".
pub fn backend_to_windows_relative(path: &str) -> String {
    normalize_backend(path)[1..].replace('/', "\\")
}

/// Resolves a link target against the link's parent; '..' clamps at the root.
pub fn resolve_backend_target(link_parent_dir: &str, target: &str) -> String {
    let t = target.replace('\\', "/");
    let mut segs: Vec<String> = Vec::new();
    let mut push_split = |p: &str| {
        for seg in p.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    segs.pop();
                }
                s => segs.push(s.to_string()),
            }
        }
    };
    if !t.starts_with('/') {
        push_split(&normalize_backend(link_parent_dir));
    }
    push_split(&t);
    if segs.is_empty() {
        return "/".to_string();
    }
    segs.iter().map(|s| format!("/{s}")).collect()
}

pub fn windows_join(a: &str, b: &str) -> String {
    if a.is_empty() {
        return b.to_string();
    }
    if b.is_empty() {
        return a.to_string();
    }
    if a.ends_with('\\') { format!("{a}{b}") } else { format!("{a}\\{b}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_normalize() {
        assert_eq!(normalize_backend("/"), "/");
        assert_eq!(normalize_backend(""), "/");
        assert_eq!(normalize_backend("a/b"), "/a/b");
        assert_eq!(normalize_backend("/a//b/"), "/a/b");
        assert_eq!(normalize_backend("\\a\\b\\"), "/a/b");
        assert_eq!(normalize_backend("/private/var/"), "/private/var");
    }

    #[test]
    fn path_join() {
        assert_eq!(join_backend("/", "var"), "/var");
        assert_eq!(join_backend("/private", "var"), "/private/var");
        assert_eq!(join_backend("/private/", "/var"), "/private/var");
    }

    #[test]
    fn path_leaf_and_parent() {
        assert_eq!(backend_leaf("/private/var"), "var");
        assert_eq!(backend_leaf("/"), "");
        assert_eq!(backend_parent("/private/var"), "/private");
        assert_eq!(backend_parent("/var"), "/");
        assert_eq!(backend_parent("/"), "/");
    }

    #[test]
    fn path_backend_to_windows_relative() {
        assert_eq!(backend_to_windows_relative("/"), "");
        assert_eq!(backend_to_windows_relative("/a/b"), "a\\b");
        assert_eq!(backend_to_windows_relative("/private/var"), "private\\var");
    }

    #[test]
    fn path_windows_join() {
        assert_eq!(windows_join("C:\\x", "y"), "C:\\x\\y");
        assert_eq!(windows_join("C:\\x\\", "y"), "C:\\x\\y");
        assert_eq!(windows_join("", "y"), "y");
        assert_eq!(windows_join("C:\\x", ""), "C:\\x");
    }

    #[test]
    fn path_resolve_symlink_target() {
        assert_eq!(resolve_backend_target("/", "/private/var"), "/private/var");
        assert_eq!(resolve_backend_target("/System/Library", "/private/var"), "/private/var");
        assert_eq!(
            resolve_backend_target("/System/Library/PrivateFrameworks", "../Frameworks/WebKit.framework"),
            "/System/Library/Frameworks/WebKit.framework"
        );
        assert_eq!(resolve_backend_target("/Library", "private/var/Keychains"), "/Library/private/var/Keychains");
        assert_eq!(resolve_backend_target("/a/b", "../../../../etc"), "/etc");
        assert_eq!(resolve_backend_target("/", ".."), "/");
        assert_eq!(resolve_backend_target("/one/two/three", "../../x"), "/one/x");
    }
}
