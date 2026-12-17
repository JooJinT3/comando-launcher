//! Captação/normalização de URLs de capas (pôsteres).
//!
//! Os catálogos antigos têm URLs sujas (aspas/atributos HTML grudados,
//! domínio `www.themoviedb.org`, miniaturas `-250x370.jpg`, tamanhos
//! pequenos do Blogger) e o site trocou muitos uploads antigos por
//! links do TMDB. Aqui centralizamos a limpeza/upgrade das URLs para
//! que catálogo, parser e cache de imagens falem a mesma língua.

struct UrlParts {
    scheme: String,
    host: String,
    path: String,
    tail: String,
}

/// Extrai host/path/query de uma URL http(s) já validada.
fn split_url(s: &str) -> Option<UrlParts> {
    let scheme_end = s.find("://")?;
    let scheme = s[..scheme_end].to_ascii_lowercase();
    let after = &s[scheme_end + 3..];
    let (authority, rest) = match after.find(['/', '?', '#']) {
        Some(i) => (&after[..i], &after[i..]),
        None => (after, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase();
    let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
    let path = rest[..path_end].to_string();
    let tail = rest[path_end..].to_string();
    Some(UrlParts {
        scheme,
        host,
        path,
        tail,
    })
}

/// Alguns `<img>` do site têm atributo sem aspas / HTML quebrado
/// (`src=https://...jpg alt=...`). Corta no começo do próximo atributo.
fn find_attr_garbage(s: &str) -> Option<usize> {
    const ATTRS: &[&str] = &[
        "alt=",
        "alt =",
        "title=",
        "class=",
        "width=",
        "height=",
        "style=",
        "loading=",
        "decoding=",
        "srcset=",
        "data-src",
        "data-lazy",
        "data-original",
    ];
    let bytes = s.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'<' || *b == b'>' || *b == b'"' || *b == b'\'' || *b == b'\n' || *b == b'\r' {
            return Some(i);
        }
        if b.is_ascii_whitespace() {
            let rest = s[i..].trim_start().to_ascii_lowercase();
            if ATTRS.iter().any(|a| rest.starts_with(a)) {
                return Some(i);
            }
        }
    }
    None
}

/// `-250x370` antes da extensão (miniatura do WordPress) → remove o sufixo
/// para pedir o arquivo original em alta resolução.
fn strip_wp_thumb(path: &str) -> String {
    let Some(slash) = path.rfind('/') else {
        return path.to_string();
    };
    let (dir, fname) = path.split_at(slash + 1);
    let Some(dot) = fname.rfind('.') else {
        return path.to_string();
    };
    let (stem, ext) = fname.split_at(dot);
    let Some(dash) = stem.rfind('-') else {
        return path.to_string();
    };
    let suffix = &stem[dash + 1..];
    let Some((w, h)) = suffix.split_once('x') else {
        return path.to_string();
    };
    let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) else {
        return path.to_string();
    };
    // só miniaturas de capa plausíveis; evita cortar nomes tipo "Blade-2x2"
    if !(40..=600).contains(&w) || !(40..=900).contains(&h) {
        return path.to_string();
    }
    format!("{dir}{}{ext}", &stem[..dash])
}

/// Sobe miniaturas do Blogger/Googleusercontent (`/s320/`, `=s350`) para
/// 1600px — o CDN do Google aceita o mesmo id em tamanho maior.
fn upgrade_google_size(host: &str, path: &str, tail: &str) -> (String, String) {
    let is_google = host == "blogger.googleusercontent.com"
        || host.ends_with(".bp.blogspot.com")
        || host.ends_with(".googleusercontent.com");
    if !is_google {
        return (path.to_string(), tail.to_string());
    }
    let ok_size = |seg: &str| -> bool {
        let Some(rest) = seg.strip_prefix('s') else {
            return false;
        };
        !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && rest.parse::<u32>().is_ok_and(|n| n > 0 && n < 1600)
    };
    let out_segs: Vec<String> = path
        .split('/')
        .map(|seg| {
            if ok_size(seg) {
                "s1600".to_string()
            } else {
                seg.to_string()
            }
        })
        .collect();
    let new_path = out_segs.join("/");
    let mut new_tail = tail.to_string();
    if let Some(eq) = new_tail.find("=s") {
        let rest = &new_tail[eq + 2..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty()
            && digits.parse::<u32>().is_ok_and(|n| n > 0 && n < 1600)
        {
            new_tail = format!("{}s1600{}", &new_tail[..eq + 1], &rest[digits.len()..]);
        }
    }
    (new_path, new_tail)
}

/// Normaliza uma URL de capa vinda do parser do site, de catálogos
/// antigos ou de dados `srcset`. Retorna `None` para valores vazios,
/// `data:` e lixo que não seja uma URL http(s).
pub fn normalize(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return None;
    }
    s = s
        .replace("&amp;", "&")
        .replace("&#038;", "&")
        .replace("&#38;", "&")
        .replace("&#8211;", "–")
        .replace("&quot;", "\"");
    s = s
        .trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace())
        .to_string();
    if let Some(i) = find_attr_garbage(&s) {
        s.truncate(i);
    }
    s = s
        .trim()
        .trim_end_matches(['"', '\'', '>', ',', ';'])
        .to_string();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("//") {
        s = format!("https://{rest}");
    } else if s.starts_with('/') {
        s = format!("https://comando1.com{s}");
    }
    let low = s.to_ascii_lowercase();
    if !(low.starts_with("http://") || low.starts_with("https://")) {
        return None;
    }
    // espaços literais no path/query viram %20
    if s.contains(' ') {
        s = s.replace(' ', "%20");
    }
    let mut u = split_url(&s)?;

    // TMDB: unifica domínios e tamanho (w500 é o usado no catálogo;
    // o cache de imagens reduz para w342 nos cards).
    let tmdb_host = matches!(
        u.host.as_str(),
        "image.tmdb.org" | "www.themoviedb.org" | "themoviedb.org" | "media.themoviedb.org"
    );
    if tmdb_host && u.path.starts_with("/t/p/") {
        let rest = &u.path[5..];
        if let Some(slash) = rest.find('/') {
            let file = &rest[slash..];
            u.path = format!("/t/p/w500{file}");
        }
        return Some(format!("https://image.tmdb.org{}{}", u.path, u.tail));
    }

    if u.host == "www.comando1.com" {
        u.host = "comando1.com".to_string();
    }
    if u.host == "comando1.com" {
        u.scheme = "https".to_string();
        u.path = strip_wp_thumb(&u.path);
        return Some(format!("{}://{}{}{}", u.scheme, u.host, u.path, u.tail));
    }

    let (new_path, new_tail) = upgrade_google_size(&u.host, &u.path, &u.tail);
    u.path = strip_wp_thumb(&new_path);
    u.tail = new_tail;
    let google_host = u.host == "blogger.googleusercontent.com"
        || u.host.ends_with(".bp.blogspot.com")
        || u.host.ends_with(".googleusercontent.com");
    let imgur_host = u.host == "i.imgur.com" || u.host == "imgur.com";
    if google_host || imgur_host {
        u.scheme = "https".to_string();
    }
    Some(format!("{}://{}{}{}", u.scheme, u.host, u.path, u.tail))
}

/// URL de pôster do TMDB a partir do `poster_path` ("/abc.jpg").
pub fn tmdb_url(poster_path: &str) -> Option<String> {
    let p = poster_path.trim();
    if p.is_empty() {
        return None;
    }
    if p.starts_with("/") {
        Some(format!("https://image.tmdb.org/t/p/w500{p}"))
    } else {
        Some(format!("https://image.tmdb.org/t/p/w500/{p}"))
    }
}

/// Capas hospedadas em `/wp-content/uploads/` do site são uploads
/// antigos (muitos removidos na migração para o TMDB). Vale pedir uma
/// capa oficial ao TMDB em paralelo para substituí-las.
pub fn is_suspect(url: &str) -> bool {
    let Some(u) = split_url(url) else {
        return false;
    };
    (u.host == "comando1.com" || u.host == "www.comando1.com")
        && u.path.contains("/wp-content/uploads/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_garbage_and_entities() {
        assert_eq!(
            normalize("https://image.tmdb.org/t/p/w500/lNzv.jpg alt=").as_deref(),
            Some("https://image.tmdb.org/t/p/w500/lNzv.jpg")
        );
        assert_eq!(
            normalize("http://i.imgur.com/Fp1O4g3.jpg\"").as_deref(),
            Some("https://i.imgur.com/Fp1O4g3.jpg")
        );
        assert_eq!(
            normalize(" https://comando1.com/a.jpg ").as_deref(),
            Some("https://comando1.com/a.jpg")
        );
        assert_eq!(normalize(""), None);
        assert_eq!(normalize("data:image/png;base64,xx"), None);
    }

    #[test]
    fn normalizes_tmdb_hosts_and_sizes() {
        assert_eq!(
            normalize("https://www.themoviedb.org/t/p/w500/abc.jpg").as_deref(),
            Some("https://image.tmdb.org/t/p/w500/abc.jpg")
        );
        assert_eq!(
            normalize("https://media.themoviedb.org/t/p/w440_and_h660_face/abc.jpg").as_deref(),
            Some("https://image.tmdb.org/t/p/w500/abc.jpg")
        );
        assert_eq!(
            normalize("https://image.tmdb.org/t/p/w342/abc.jpg").as_deref(),
            Some("https://image.tmdb.org/t/p/w500/abc.jpg")
        );
    }

    #[test]
    fn upgrades_thumbnails_and_google_sizes() {
        assert_eq!(
            normalize("https://site.com/wp-content/uploads/2017/03/salemS03-240x360.jpg")
                .as_deref(),
            Some("https://site.com/wp-content/uploads/2017/03/salemS03.jpg")
        );
        assert_eq!(
            normalize("https://blogger.googleusercontent.com/img/abc/s350/Top%20Gun.jpg")
                .as_deref(),
            Some("https://blogger.googleusercontent.com/img/abc/s1600/Top%20Gun.jpg")
        );
        assert_eq!(
            normalize("https://1.bp.blogspot.com/-x/y/s320/Cidad%C3%A3o.jpg").as_deref(),
            Some("https://1.bp.blogspot.com/-x/y/s1600/Cidad%C3%A3o.jpg")
        );
        // não mexe em sufixo que não é dimensão
        assert_eq!(
            normalize("https://site.com/img/poster-2024.jpg").as_deref(),
            Some("https://site.com/img/poster-2024.jpg")
        );
    }

    #[test]
    fn resolves_relative_and_protocol_relative() {
        assert_eq!(
            normalize("//i.imgur.com/x.jpg").as_deref(),
            Some("https://i.imgur.com/x.jpg")
        );
        assert_eq!(
            normalize("/wp-content/uploads/x.jpg").as_deref(),
            Some("https://comando1.com/wp-content/uploads/x.jpg")
        );
    }

    #[test]
    fn detects_suspect_site_uploads() {
        assert!(is_suspect(
            "https://comando1.com/wp-content/uploads/2017/03/x.jpg"
        ));
        assert!(!is_suspect("https://image.tmdb.org/t/p/w500/x.jpg"));
        assert!(!is_suspect("https://comando1.com/outro/x.jpg"));
    }
}
