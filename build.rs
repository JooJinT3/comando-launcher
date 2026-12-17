fn main() {
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        // app.rc embute: manifest (UAC asInvoker + Win10/11 + PerMonitorV2),
        // ícone e VERSIONINFO (empresa/descrição/versão) — melhora a
        // reputação do exe no SmartScreen e nas propriedades do arquivo
        let _ = embed_resource::compile("app.rc", embed_resource::NONE);
    }
}
