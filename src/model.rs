use serde::{Deserialize, Serialize};

/// Informações básicas para filtros (cache leve ~200 filmes por bloco)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MovieLite {
    pub id: u64,
    pub title: String,
    pub title_orig: Option<String>,
    pub year: Option<u16>,
    pub imdb: Option<f32>,
    pub genres: Vec<String>,
    pub qualities: Vec<String>,
    pub audio: AudioType,
    pub is_series: bool,
    pub date: String,
    pub link: String,
    /// sinopse normalizada (sem acento, minúscula) truncada — índice de
    /// busca; #[serde(default)] mantém o cache lite antigo legível
    #[serde(default)]
    pub search_text: String,
}

/// Um magnet link extraído do post, com o texto do botão do site
/// (ex: "Download Dublado 1080p", "Download Legendado")
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MagnetLink {
    pub label: String,
    pub magnet: String,
}

/// link dentro de um item do post (magnet ou externa tipo "Legenda")
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostLink {
    pub text: String,
    pub url: String,
}

/// uma linha do post: "Episódio 01:" + seus links (720p | 1080p | Legenda)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostItem {
    pub label: String,
    pub links: Vec<PostLink>,
}

/// seção do post: ":: LEGENDADO ::", ":: DUBLADO ::", "DUBLADO 1080p" etc.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostSection {
    pub title: String,
    pub items: Vec<PostItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Movie {
    pub id: u64,
    pub title: String,
    pub title_orig: Option<String>,
    pub year: Option<u16>,
    pub imdb: Option<f32>,
    pub imdb_url: Option<String>,
    pub genres: Vec<String>,
    /// variantes de qualidade encontradas, ex: ["720p", "1080p", "4K"]
    pub qualities: Vec<String>,
    /// linha bruta do campo Qualidade do post
    pub quality_raw: String,
    pub audio: AudioType,
    /// "Dublado Oficial" aparece no título do post
    pub official_dub: bool,
    pub format: Option<String>,
    pub language: Option<String>,
    pub subtitle: Option<String>,
    pub size: Option<String>,
    pub duration: Option<String>,
    pub audio_quality: Option<String>,
    pub video_quality: Option<String>,
    pub server: Option<String>,
    pub synopsis: Option<String>,
    pub poster: Option<String>,
    pub link: String,
    pub magnet: Option<String>,
    /// todos os magnets do post (o site oferece dublado/legendado/dual
    /// como links separados) — #[serde(default)] mantém o cache antigo
    #[serde(default)]
    pub magnets: Vec<MagnetLink>,
    /// estrutura completa do post (seções de áudio → episódios → links),
    /// parseada do HTML — a página de detalhe replica o post original
    #[serde(default)]
    pub sections: Vec<PostSection>,
    pub watch_online: Option<String>,
    pub date: String,
    pub is_series: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioType {
    Dublado,
    Dual,
    Legendado,
    Desconhecido,
}

impl AudioType {
    pub fn label(self) -> &'static str {
        match self {
            AudioType::Dublado => "Dublado",
            AudioType::Dual => "Dual Áudio",
            AudioType::Legendado => "Legendado",
            AudioType::Desconhecido => "?",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Filters {
    pub search: String,
    pub genres: Vec<String>,
    pub year_min: Option<u16>,
    pub year_max: Option<u16>,
    pub imdb_min: f32,
    pub qualities: Vec<String>,
    pub audio: Vec<AudioType>,
    /// 0 = todos, 1 = filmes, 2 = séries
    pub media_type: u8,
    pub sort: SortMode,
    pub favorites_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortMode {
    Recentes,
    Nota,
    Ano,
    Titulo,
}

impl Default for SortMode {
    fn default() -> Self {
        SortMode::Recentes
    }
}


/// Categorias fixas de gênero oferecidas na UI (filtragem client-side
/// sobre o campo "Gênero" do post, então não dependem de IDs do WP).
pub const KNOWN_GENRES: &[&str] = &[
    "Ação",
    "Aventura",
    "Animação",
    "Anime",
    "Biografia",
    "Comédia",
    "Crime",
    "Documentário",
    "Drama",
    "Esporte",
    "Família",
    "Fantasia",
    "Ficção",
    "Ficção Científica",
    "Faroeste",
    "Guerra",
    "História",
    "Mistério",
    "Musical",
    "Romance",
    "Suspense",
    "Terror",
    "Clássico",
];
