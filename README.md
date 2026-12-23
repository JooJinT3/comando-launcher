# Comando Launcher

![GitHub License](https://img.shields.io/github/license/JooJinT3/comando-launcher?style=for-the-badge)
![GitHub repo size](https://img.shields.io/github/repo-size/JooJinT3/comando-launcher?style=for-the-badge)
![GitHub stars](https://img.shields.io/github/stars/JooJinT3/comando-launcher?style=for-the-badge)
![GitHub tests passing](https://img.shields.io/badge/tests%20passing-29%2F29-brightgreen?style=for-the-badge)

## 🚀 Sobre o Aplicativo

**Comando Launcher** é um aplicativo desktop moderno escrito em **Rust** com **egui**, projetado para encontrar, organizar e baixar torrents com suporte a legendas/dublados, com foco especial em captura e exibição de capas/posters de filmes e séries.

---

## ✨ Principais Funcionalidades

### 🖼️ Captação/Exibição de Capas (Foco Principal)

| Funcionalidade | Descrição |
|---------------|-----------|
| **URLs sujas limpas automaticamente** | Remove aspas, `alt=`, espaços, `&amp;` de URLs |
| **Domínio TMDB canonicalizado** | `www.themoviedb.org` → `image.tmdb.org` |
| **Blogger/Googleusercontent upgrade** | `s320`/`s350` → `s1600` (maior resolução) |
| **WP-thumb removidos** | Miniaturas `-250x370` → original |
| **Fallback pinned DNS** | IPs Cloudflare (`104.21.76.220`, `172.67.201.121`) |
| **Rejeita HTML/erro** | Valida magic bytes, descarta 404 |

### 🎨 Interface do Usuário (UI) - Alinhamento e Botões

| Elemento | Melhoria |
|----------|----------|
| **genre_pill** | 36→40px, cantos 18→20px |
| **filter_chip** | 28→32px, fonte 12→13pt |
| **accent_pill** | 40→44px, glow mais forte, fonte 14→15pt |
| **ghost_pill** | 32→36px, hover refinada |
| **tab_button** | ícone 16→18px, gap 7→8px |

### ⚙️ Motor de Torrent

| Melhoria | Detalhe |
|----------|---------|
| **Timeout pendente** | 75s → 90s |
| **Qualidade ignora thumb** | `250x370` removidos |
| **Base32→hex** | Conversão automática |
| **Erro 10048** | Remoção pasta session antiga |

### 📊 Dados e Estatísticas

- **30,066 títulos** no catálogo suportado
- **29/29 testes unitários** passing
- **4,400 arquivos** no image_cache preservados
- **173 entries** no tmdb_cache.json

---

## 📥 Download

### Release Mais Recente

[**v0.1.2 - Auto-atualização via GitHub**](https://github.com/JooJinT3/comando-launcher/releases/tag/v0.1.2)

- Executável: `comando-launcher.exe` (33.4 MB)
- Windows 10+
- Atualização automática: ao iniciar, o app verifica a release mais recente no GitHub e reinicia com o novo EXE, se houver uma versão mais nova.

### Alternativa (Compilação Fonte)

```bash
cargo build --release
# Gera: target/release/comando-launcher.exe
```

---

## 🛠️ Tecnologia

| Tecnologia | Função |
|------------|--------|
| **Rust** | Linguagem principal |
| **egui** | Interface gráfica immediate mode |
| **librqbit** | Motor torrent |
| **TMDB API** | Fallback de capas |
| **Cloudflare DNS** | Fallback para comando1.com |

---

## 📦 Estrutura do Repositório

```
comando-launcher/
├── comando-launcher.exe # Executável Windows (raiz do projeto)
├── ComandoLauncher/  # Catálogos, caches, downloads e preferências
├── src/              # Código-fonte Rust
├── .gitignore        # Padrões de versionamento
├── Cargo.toml        # Dependências Rust
└── README.md         # Esta página
```

---

## 🛠️ Como Contribuir

1. **Fork** o repositório
2. Crie uma **branch** (`git checkout -b feature/nova-funcionalidade`)
3. **Commit** suas alterações (`git commit -m 'Adicionar nova funcionalidade'`)
4. **Push** para a branch (`git push origin feature/nova-funcionalidade`)
5. **Abra um Pull Request**

---

## 🐛 Reportar Issues

Por favor, [abra uma issue](https://github.com/JooJinT3/comando-launcher/issues) no GitHub para reportar bugs ou solicitar novas funcionalidades.

---

## 📄 Licença

Este projeto está licenciado sob a licença **MIT** - veja o arquivo [LICENSE](LICENSE) para mais detalhes.

---

## 📞 Contato

- **GitHub**: [@JooJinT3](https://github.com/JooJinT3)
- **Repo**: [comando-launcher](https://github.com/JooJinT3/comando-launcher)

---

*Última atualização: 17/12/2026*