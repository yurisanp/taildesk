//! Este computador como controlador: "Conectar" abre a janela da sessão (`12-levantamento-ux.md`
//! §5.3 e §5.6), com as etapas de conexão, abas dos monitores, mouse sobre o vídeo, teclado
//! traduzido, o vídeo do monitor ativo e o cursor do host desenhado por cima do vídeo.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::platform::PointerEventButton;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};
use taildesk_codec::{CodecVideo, QuadroYuv};
use taildesk_keyboard::{Controller, Hid, KeyMsg, Keymap, Level, Mode, Mods, Translation};
use taildesk_media::video::RecepcaoVideo;
use taildesk_overlay::{Overlay, SystemOverlay};
use taildesk_proto::control::{
    AbsPos, AudioPrefs, AudioProfile, AudioSelected, AudioStopReason, Button, ClientKind, Codec,
    CodecCap, CodecSelected, Control, ErrorCode, Feature, Hello, KeyboardInfo, KeyboardSource,
    MouseButton, MouseMove, Msg, Platform, QualityPrefs, RequestKeyframe, Scroll, SetVideoQuality,
    StartAudio, StopAudio, VideoStopReason, mouse_move,
};
use taildesk_session::conexao::controlador::{EventoControlador, Sessao};

use crate::som::SomControlador;

/// `stream_id` do som do sistema (o único stream de áudio por sessão).
const STREAM_SOM: u8 = taildesk_proto::media::AUDIO_STREAM_MIN;
use taildesk_session::conexao::{PORTA, clipboard};
use taildesk_session::{
    ControllerState, CursorControlador, EndReason, UmPorVez, atalho, atalho_tela_cheia,
};
use taildesk_transport::{Pin, client_endpoint};
use taildesk_tsapi::LocalApi;
use taildesk_ui::{
    AbaMonitor, JanelaMonitor, JanelaSessao, LinhaDiag, MensagemChat, NivelQualidade, OpcaoCodec,
};
use tokio::sync::{mpsc, oneshot};

use crate::config::{ModoMonitores, PrefsMonitores};
use crate::preferencias::{self, CODECS, TAXAS_KBPS};
use crate::video::{Contadores, DecoderMedido, Recepcoes, Tela, ler_datagramas, travar};
use crate::{config, no_app};

mod area;
mod arquivos;
mod diagnostico;
mod qualidade;

use diagnostico::{Diagnostico, Rede};
use qualidade::Nivel;

/// Atualização do painel de diagnóstico.
const INTERVALO_DIAGNOSTICO: Duration = Duration::from_secs(1);
/// Rota do Tailscale (pede um `ping` disco ao `tailscaled`, então menos vezes).
const INTERVALO_ROTA: Duration = Duration::from_secs(10);
/// `ReceiverReport` de cada monitor recebido, para o controle de taxa do host.
const INTERVALO_RELATORIO: Duration = Duration::from_millis(250);

type IdLocal = u64;

/// Layout deste computador (o controlador traduz a partir dele).
fn teclado_local() -> (Keymap, String) {
    #[cfg(windows)]
    {
        let k = taildesk_platform::teclado::windows::ler_keymap_ativo();
        let id = k.name.clone();
        (k, id)
    }
    #[cfg(target_os = "linux")]
    {
        use taildesk_platform::teclado::xkb;
        let (layout, variante) =
            xkb::layout_da_sessao().unwrap_or_else(|| ("us".into(), String::new()));
        match xkb::ler_keymap_nomes(&layout, &variante, &xkb::locale_da_sessao()) {
            Ok(k) => {
                let id = k.name.clone();
                (k, id)
            }
            Err(_) => (Keymap::default(), String::new()),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        (Keymap::default(), String::new())
    }
}

/// Código físico do winit → HID. No Windows o winit dá o scancode (com 0xE0 nos estendidos);
/// no Linux, o código evdev.
fn hid_de(tecla: winit::keyboard::PhysicalKey) -> Option<Hid> {
    use winit::platform::scancode::PhysicalKeyExtScancode;
    let codigo = u16::try_from(tecla.to_scancode()?).ok()?;
    if cfg!(windows) {
        taildesk_keyboard::codes::scancode_to_hid(codigo)
    } else {
        taildesk_keyboard::codes::evdev_to_hid(codigo)
    }
}

fn texto_fim(r: EndReason, host: &str) -> String {
    match r {
        EndReason::Refused => format!("{host} recusou o acesso."),
        EndReason::NoAnswer => format!("Ninguém respondeu em {host}."),
        EndReason::NotAllowed => format!("{host} não aceita conexões deste computador."),
        EndReason::VersionMismatch => format!("{host} usa outra versão do TailDesk."),
        EndReason::ByHost => format!("{host} encerrou a sessão."),
        EndReason::ByUser => "Você encerrou a sessão.".into(),
        EndReason::ProtocolError => format!("{host} mandou algo inesperado; sessão encerrada."),
        EndReason::Lost => format!("A conexão com {host} caiu."),
        EndReason::BadPassword => format!("A senha de acesso de {host} não confere."),
        EndReason::TooManyAttempts => format!(
            "Senhas erradas demais: {host} não aceita senha deste computador por alguns minutos."
        ),
    }
}

/// Senha de acesso digitada na janela da sessão, para a próxima conexão ao mesmo host.
#[derive(Clone)]
pub struct SenhaDigitada {
    pub senha: String,
    /// Guardar no cofre do sistema quando o host aceitar.
    pub salvar: bool,
}

impl std::fmt::Debug for SenhaDigitada {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SenhaDigitada")
            .field("salvar", &self.salvar)
            .finish_non_exhaustive()
    }
}

/// De onde veio a senha mandada no `Hello`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OrigemSenha {
    #[default]
    Nenhuma,
    Salva,
    Digitada,
}

/// Nome da senha de acesso de um host no cofre do sistema.
fn segredo_senha(node: &str) -> String {
    format!("senha-acesso:{node}")
}

/// Uma sessão aberta numa janela.
struct SessaoUi {
    id: IdLocal,
    janela: JanelaSessao,
    host: String,
    saida: Option<mpsc::Sender<Control>>,
    fechar: Option<oneshot::Sender<()>>,
    estado: ControllerState,
    monitores: UmPorVez,
    /// Monitores do `HelloAck` (o vídeo só é pedido depois de liberado).
    displays: Vec<taildesk_proto::control::DisplayInfo>,
    cursor: CursorControlador,
    /// Imagem de cada forma de cursor já convertida (hash → imagem).
    imagens_cursor: HashMap<u64, Image>,
    teclado: Controller,
    tag_local: String,
    /// AltGr existe no layout local (então o Alt direito é AltGr).
    tem_altgr: bool,
    mods_presos: Vec<Hid>,
    /// Último ponto do mouse sobre o vídeo, para desenhar o cursor sem esperar o host.
    local: Option<(u32, u16, u16)>,
    botoes: u8,
    painel: arquivos::Painel,
    /// Recepção e decode de cada monitor recebido (a task dos datagramas entrega aqui).
    recepcoes: Recepcoes,
    /// Imagem de cada monitor recebido (`display_id` → tela), mostrada na janela da sessão
    /// ou na janela do destacado.
    telas: HashMap<u32, Tela>,
    /// Monitor que a janela da sessão mostra agora.
    mostrado: Option<u32>,
    /// Abas destacadas em janela própria (`display_id` → janela).
    janelas: HashMap<u32, JanelaMonitor>,
    /// Último quadro de cada monitor, para a janela que passa a mostrá-lo não ficar preta até
    /// o próximo (com a tela parada, pode demorar).
    ultimas: HashMap<u32, Image>,
    contadores: Arc<Contadores>,
    diagnostico: Diagnostico,
    /// Codecs que este computador decodifica e que o host codifica (do `HelloAck`).
    decodifica: Vec<Codec>,
    codifica: Vec<Codec>,
    /// Codec e taxa pedidos ao host (Configurações → Sessão, depois o seletor da janela).
    qualidade: QualityPrefs,
    /// Último nível do indicador e se a rota era relay (para avisar quando piora).
    nivel: Nivel,
    relay: bool,
    /// Área de transferência compartilhada (ligada ao vivo com a permissão).
    area: area::Area,
    rt: tokio::runtime::Handle,
    /// Para conectar de novo com a senha digitada: o nome e o IP da lista de dispositivos.
    conexao: (String, IpAddr),
    /// O host aceita senha de acesso (do `HelloAck`).
    host_tem_senha: bool,
    /// O host atende Ctrl+Alt+Del (`HelloAck.secure_attention`).
    host_atencao: bool,
    senha_usada: OrigemSenha,
    /// Som do computador remoto: a saída aberta, o destino dos datagramas e o botão.
    som: Option<SomControlador>,
    som_destino: crate::som::Destino,
    som_ligado: bool,
    som_permitido: bool,
    /// Conversa de chat da sessão (`ChatMessage`), mais antiga primeiro.
    chat: Vec<MensagemChat>,
    /// O campo do chat tem o foco: o teclado fica na janela em vez de ir para o host.
    chat_digitando: bool,
    /// Tecla de um atalho do controlador (Ctrl+Alt+F): a soltura dela também não vai ao host.
    engolida: Option<Hid>,
    /// "Usar todos os meus monitores" ligado: cada monitor do host em tela cheia num local.
    todos: bool,
    /// Host na tailnet (`node_stable_id`), para lembrar a preferência de monitores dele.
    node: Option<String>,
    /// Como abrir os monitores e "Seguir o mouse" (a lembrada para o host, ou o padrão).
    prefs_monitores: PrefsMonitores,
    /// Abrir "Usar todos os meus monitores" assim que a sessão ficar ao vivo.
    todos_ao_conectar: bool,
}

impl SessaoUi {
    /// Repõe a conversa na janela depois de mudar.
    fn desenhar_chat(&self) {
        self.janela
            .set_chat(ModelRc::new(VecModel::from(self.chat.clone())));
    }

    /// Guarda e mostra uma mensagem; marca não lida se o painel estiver fechado (só as recebidas).
    fn chat_recebido(&mut self, texto: String) {
        self.chat.push(MensagemChat {
            eu: false,
            texto: texto.into(),
        });
        self.desenhar_chat();
        if !self.janela.get_chat_aberto() {
            self.janela
                .set_chat_nao_lidas(self.janela.get_chat_nao_lidas() + 1);
        }
    }
    /// Campo de senha enquanto espera alguém aceitar num host que aceita senha.
    fn mostrar_senha(&self) {
        let esperando = matches!(self.estado, ControllerState::AwaitingConsent { .. });
        self.janela
            .set_pede_senha(self.host_tem_senha && (esperando || self.janela.get_pede_senha()));
    }

    /// Fim da sessão: o que dizer no campo de senha.
    fn fim_senha(&self, r: EndReason) {
        let (mostra, erro) = match (r, self.senha_usada) {
            (EndReason::BadPassword, OrigemSenha::Salva) => {
                (true, "A senha salva não vale mais. Digite a nova.")
            }
            (EndReason::BadPassword, _) => (true, "Senha errada. Tente de novo."),
            (EndReason::NoAnswer | EndReason::Refused, _) => (self.host_tem_senha, ""),
            _ => (false, ""),
        };
        self.janela.set_pede_senha(mostra);
        self.janela.set_erro_senha(erro.into());
    }

    fn enviar(&self, mut msg: Msg) {
        if let Msg::StopVideo(v) = &msg {
            self.parar_video(v.display_id);
        }
        // Todo vídeo novo já sai com o codec e a taxa escolhidos.
        if let Msg::StartVideo(v) = &mut msg {
            v.wanted = Some(self.qualidade);
        }
        if let Some(s) = &self.saida {
            let _ = s.try_send(Control { msg: Some(msg) });
        }
    }

    fn enviar_todas(&self, msgs: Vec<Msg>) {
        for m in msgs {
            self.enviar(m);
        }
    }

    /// `CodecSelected`: começa a receber e decodificar o vídeo desse monitor.
    fn iniciar_video(&mut self, c: &CodecSelected) {
        let Ok(stream) = u8::try_from(c.stream_id) else {
            return;
        };
        let display = c.display_id;
        let mut falhas = Vec::new();
        let codec = match Codec::try_from(c.codec) {
            Ok(Codec::Hevc) => CodecVideo::Hevc,
            Ok(Codec::Av1) => CodecVideo::Av1,
            Ok(Codec::PyroWave) => CodecVideo::PyroWave,
            _ => CodecVideo::H264,
        };
        let decoder = taildesk_codec::abrir_decoder(codec, &mut falhas);
        for (opcao, e) in falhas {
            eprintln!(
                "taildesk: decoder {} ({}) indisponível: {e}",
                opcao.backend,
                opcao.gpu.as_deref().unwrap_or("CPU")
            );
        }
        let decoder = match decoder {
            Ok(d) => DecoderMedido::novo(d, self.contadores.clone()),
            Err(e) => {
                self.janela
                    .set_etapa(format!("Não foi possível decodificar o vídeo: {e}").into());
                return;
            }
        };
        self.diagnostico.video(c);
        let (caixa, id) = (self.telas.entry(display).or_default().caixa(), self.id);
        let ao_quadro = Box::new(move |_: u32, q: &QuadroYuv<'_>| {
            if caixa.guardar(q) {
                na_sessao(id, move |s| s.mostrar_quadro(display));
            }
        });
        let saida = self.saida.clone();
        let contadores = self.contadores.clone();
        let pedir_chave = Arc::new(move || {
            contadores.pedidos_chave.fetch_add(1, Ordering::Relaxed);
            if let Some(s) = &saida {
                let _ = s.try_send(Control {
                    msg: Some(Msg::RequestKeyframe(RequestKeyframe {
                        display_id: display,
                    })),
                });
            }
        });
        match RecepcaoVideo::iniciar(display, stream, Box::new(decoder), ao_quadro, pedir_chave) {
            Ok(r) => {
                let mut m = travar(&self.recepcoes);
                m.retain(|_, (d, _)| *d != display);
                m.insert(stream, (display, r));
            }
            Err(e) => eprintln!("taildesk: vídeo: {e}"),
        }
    }

    /// Botão do som: liga ou desliga o som do computador remoto.
    fn pedir_som(&mut self, ligar: bool) {
        self.som_ligado = ligar;
        self.janela.set_som_ligado(ligar);
        if !self.ao_vivo() || !self.som_permitido {
            return;
        }
        if ligar {
            self.enviar(Msg::StartAudio(StartAudio {
                stream_id: u32::from(STREAM_SOM),
                prefs: Some(AudioPrefs {
                    profile: AudioProfile::Auto as i32,
                    max_kbps: 0,
                    channels: 2,
                }),
            }));
        } else {
            self.som = None;
            self.enviar(Msg::StopAudio(StopAudio {
                stream_id: u32::from(STREAM_SOM),
            }));
        }
    }

    /// O host começou a mandar o som: abre a saída de som local.
    fn som_escolhido(&mut self, a: &AudioSelected) {
        let Ok(stream) = u8::try_from(a.stream_id) else {
            return;
        };
        if !self.som_ligado {
            return;
        }
        let (id, destino) = (self.id, self.som_destino.clone());
        let tarefa = self
            .rt
            .spawn_blocking(move || SomControlador::iniciar(stream, destino));
        self.rt.spawn(async move {
            let r = tarefa.await.map_err(|e| e.to_string()).and_then(|r| r);
            na_sessao(id, move |s| match r {
                Ok(som) if s.som_ligado => s.som = Some(som),
                Ok(_) => {}
                Err(e) => {
                    eprintln!("taildesk: saída de som: {e}");
                    s.janela
                        .set_toast(format!("Não foi possível tocar o som: {e}").into());
                    s.pedir_som(false);
                }
            });
        });
    }

    fn parar_video(&self, display: u32) {
        travar(&self.recepcoes).retain(|_, (d, _)| *d != display);
    }

    /// Chamado pelo decode (pela fila da interface) quando há quadro novo do monitor `display`.
    fn mostrar_quadro(&mut self, display: u32) {
        let Some(img) = self.telas.get_mut(&display).and_then(Tela::proxima_imagem) else {
            return;
        };
        self.contadores.exibidos.fetch_add(1, Ordering::Relaxed);
        self.ultimas.insert(display, img.clone());
        if let Some(j) = self.janelas.get(&display) {
            j.set_quadro(img);
            j.set_tem_video(true);
        } else if self.monitores.ativo() == Some(display) {
            self.janela.set_quadro(img);
            self.janela.set_tem_video(true);
        }
    }

    /// Recalcula o painel de diagnóstico (uma vez por [`INTERVALO_DIAGNOSTICO`]).
    fn atualizar_diagnostico(&mut self, rede: Rede) {
        self.diagnostico.rede(rede);
        let linhas = self.diagnostico.linhas(&self.contadores);
        if self.janela.get_diagnostico_aberto() {
            self.janela
                .set_diagnostico(ModelRc::new(VecModel::from(linhas)));
        }
        self.atualizar_qualidade();
    }

    /// Codecs do seletor: disponível quando este computador decodifica e o host codifica.
    fn opcoes_codec(&self) -> Vec<OpcaoCodec> {
        CODECS
            .iter()
            .map(|&(c, nome)| {
                let (aqui, la) = (
                    c == Codec::Unspecified || self.decodifica.contains(&c),
                    c == Codec::Unspecified || self.codifica.contains(&c),
                );
                let motivo = match (aqui, la) {
                    (true, true) => String::new(),
                    (false, false) => "nenhum dos dois computadores tem".into(),
                    (false, true) => "este computador não decodifica".into(),
                    (true, false) => format!("{} não codifica", self.host),
                };
                OpcaoCodec {
                    nome: nome.into(),
                    disponivel: aqui && la,
                    motivo: motivo.into(),
                }
            })
            .collect()
    }

    /// Seletor da janela com o que as duas máquinas têm; o codec das Configurações que faltar
    /// de um lado vira automático.
    fn preparar_seletor(&mut self) {
        let opcoes = self.opcoes_codec();
        let pedido = preferencias::indice_codec(self.qualidade.codec());
        let indice = if opcoes.get(pedido).is_some_and(|o| o.disponivel) {
            pedido
        } else {
            self.qualidade.codec = Codec::Unspecified.into();
            0
        };
        let aviso: Vec<String> = opcoes
            .iter()
            .filter(|o| !o.disponivel)
            .map(|o| format!("{}: {}", o.nome, o.motivo))
            .collect();
        self.janela.set_aviso_codecs(aviso.join(" · ").into());
        self.janela.set_codecs(ModelRc::new(VecModel::from(opcoes)));
        self.janela.set_codec_escolhido(indice as i32);
        self.janela.set_taxas(ModelRc::new(VecModel::from(
            preferencias::rotulos_taxa_curtos(),
        )));
        self.janela
            .set_taxa_escolhida(preferencias::indice_taxa(self.qualidade.bitrate_kbps) as i32);
    }

    /// Seletor da janela: vale para o monitor que está saindo e para os próximos.
    fn mudar_qualidade(&mut self, codec: Option<usize>, taxa: Option<usize>) {
        if let Some(c) = codec.and_then(|i| CODECS.get(i)) {
            self.qualidade.codec = c.0.into();
        }
        if let Some(&t) = taxa.and_then(|i| TAXAS_KBPS.get(i)) {
            self.qualidade.bitrate_kbps = t;
        }
        let recebidos = self
            .monitores
            .ativo()
            .into_iter()
            .chain(self.monitores.destacados().iter().copied());
        for display_id in recebidos.collect::<Vec<_>>() {
            self.enviar(Msg::SetVideoQuality(SetVideoQuality {
                display_id,
                wanted: Some(self.qualidade),
            }));
        }
    }

    /// Indicador da barra e painel de qualidade (uma vez por [`INTERVALO_DIAGNOSTICO`]).
    fn atualizar_qualidade(&mut self) {
        let m = self.diagnostico.medida().clone();
        let a = qualidade::avaliar(&m);
        self.janela.set_qualidade(match a.nivel {
            Nivel::Medindo => NivelQualidade::Medindo,
            Nivel::Ruim => NivelQualidade::Ruim,
            Nivel::Regular => NivelQualidade::Regular,
            Nivel::Boa => NivelQualidade::Boa,
            Nivel::Excelente => NivelQualidade::Excelente,
        });
        self.janela.set_qualidade_resumo(a.resumo.as_str().into());
        self.janela.set_qualidade_frase(a.frase.as_str().into());
        let relay = m
            .rota
            .as_ref()
            .is_some_and(|r| r.kind == taildesk_overlay::PathKind::Relayed);
        // Avisa uma vez quando a conexão vira relay ou cai para ruim (§5.6: "o HUD aparece
        // sozinho quando a conexão vira relay ou a qualidade cai").
        if relay && !self.relay {
            self.janela
                .set_toast("Conexão via relay do Tailscale: a qualidade pode cair.".into());
        } else if a.nivel == Nivel::Ruim && self.nivel > Nivel::Ruim {
            self.janela
                .set_toast(format!("A conexão piorou: {}", a.frase).into());
        }
        self.relay = relay;
        self.nivel = a.nivel;
        if !self.janela.get_qualidade_aberta() {
            return;
        }
        let linha = |rotulo: &str, valor: String| LinhaDiag {
            rotulo: rotulo.into(),
            valor: valor.into(),
            titulo: false,
        };
        let num = |v: f64| format!("{v:.1}").replace('.', ",");
        let mut l = vec![linha("Rota", qualidade::texto_rota(m.rota.as_ref()))];
        l.push(linha(
            "Latência",
            format!(
                "{} ms (variação ±{} ms)",
                m.rtt.as_millis(),
                m.variacao.as_millis()
            ),
        ));
        if m.com_host {
            l.push(linha(
                "Perda",
                format!("{} %", num(f64::from(m.perda_ppm) / 10_000.0)),
            ));
            l.push(linha(
                "Banda estimada",
                if qualidade::banda_medida(&m) {
                    format!("{} Mbit/s", num(f64::from(m.banda_kbps) / 1000.0))
                } else if m.banda_kbps > 0 {
                    format!(
                        "mais de {} Mbit/s (o vídeo usa pouco)",
                        num(f64::from(m.banda_kbps) / 1000.0)
                    )
                } else {
                    "—".into()
                },
            ));
        }
        if let Some(c) = a.classe {
            l.push(linha(
                "Classe de rede",
                format!(
                    "{} ({})",
                    qualidade::nome_classe(c),
                    qualidade::descricao_classe(c)
                ),
            ));
        }
        if let (Some(v), Some(h)) = (
            self.diagnostico.codec_selecionado(),
            self.diagnostico.stats_host(),
        ) {
            let codec = CODECS[preferencias::indice_codec(v.codec())].1;
            l.push(linha(
                "Vídeo",
                format!(
                    "{codec} · {} · {} Mbit/s · {} fps{}",
                    h.encoder,
                    num(f64::from(m.video_kbps) / 1000.0),
                    num(m.fps_exibidos),
                    if m.fps_enviados < 1.0 {
                        " (tela parada)"
                    } else if self.qualidade.bitrate_kbps > 0 {
                        " (taxa fixa)"
                    } else {
                        ""
                    }
                ),
            ));
        }
        self.janela
            .set_qualidade_linhas(ModelRc::new(VecModel::from(l)));
    }

    fn ao_vivo(&self) -> bool {
        matches!(self.estado, ControllerState::Live { .. })
    }

    fn controla(&self) -> bool {
        matches!(self.estado, ControllerState::Live { permissions } if permissions.control)
    }

    fn mods(&self) -> Mods {
        let mut m = Mods::NONE;
        for &h in &self.mods_presos {
            m = m.with(match h {
                0xE0 | 0xE4 => Mods::CTRL,
                0xE1 | 0xE5 => Mods::SHIFT,
                0xE2 => Mods::ALT,
                0xE6 if self.tem_altgr => Mods::ALTGR,
                0xE6 => Mods::ALT,
                0xE3 | 0xE7 => Mods::META,
                _ => Mods::NONE,
            });
        }
        m
    }

    /// Faixa de abas e janelas dos destacados conforme o estado dos monitores.
    fn abas(&mut self) {
        self.sincronizar_janelas();
        // Monitores mudaram: acerta a prioridade com a janela que tem o foco.
        self.focou(self.monitores.janela_foco());
        let abas: Vec<AbaMonitor> = if self.monitores.mostrar_abas() {
            self.monitores
                .abas()
                .into_iter()
                .map(|a| AbaMonitor {
                    texto: format!(
                        "{} · {}{}",
                        a.numero,
                        a.rotulo,
                        if a.principal { " ★" } else { "" }
                    )
                    .into(),
                    ativa: a.ativa,
                    liberada: a.liberado,
                    destacada: a.destacada,
                })
                .collect()
        } else {
            Vec::new()
        };
        self.janela.set_abas(ModelRc::new(VecModel::from(abas)));
    }

    /// Abre a janela de cada destacado novo, fecha a dos que voltaram para as abas e põe na
    /// janela da sessão o último quadro do monitor que ela passou a mostrar.
    fn sincronizar_janelas(&mut self) {
        let destacados = self.monitores.destacados().to_vec();
        let sairam: Vec<u32> = self
            .janelas
            .keys()
            .copied()
            .filter(|d| !destacados.contains(d))
            .collect();
        for d in sairam {
            if let Some(j) = self.janelas.remove(&d) {
                let _ = j.hide();
            }
        }
        for d in destacados {
            if !self.janelas.contains_key(&d) {
                self.abrir_janela(d);
            }
        }
        let ativo = self.monitores.ativo();
        let monitores = &self.monitores;
        let visto = |d: &u32| Some(*d) == ativo || monitores.destacado(*d);
        self.telas.retain(|d, _| visto(d));
        // A última imagem de cada monitor fica: ao voltar para ele, aparece na hora, enquanto o
        // vídeo retoma.
        self.ultimas.retain(|d, _| monitores.monitor(*d).is_some());
        if self.mostrado != ativo {
            self.mostrado = ativo;
            match ativo.and_then(|d| self.ultimas.get(&d)) {
                Some(img) => {
                    self.janela.set_quadro(img.clone());
                    self.janela.set_tem_video(true);
                }
                None => self.janela.set_tem_video(false),
            }
        }
    }

    /// Janela própria do monitor `display` (aba destacada).
    fn abrir_janela(&mut self, display: u32) {
        let j = match JanelaMonitor::new() {
            Ok(j) => j,
            Err(e) => {
                self.janela
                    .set_toast(format!("Não foi possível abrir a janela do monitor: {e}").into());
                let mut out = Vec::new();
                self.monitores.recolocar(display, &mut out);
                self.enviar_todas(out);
                return;
            }
        };
        let numero = self
            .monitores
            .abas()
            .iter()
            .find(|a| a.display_id == display)
            .map(|a| format!("Monitor {} · {}", a.numero, a.rotulo))
            .unwrap_or_default();
        j.set_host(self.host.as_str().into());
        j.set_monitor(numero.into());
        j.set_ao_vivo(self.ao_vivo());
        if let Some(img) = self.ultimas.get(&display) {
            j.set_quadro(img.clone());
            j.set_tem_video(true);
        }
        let id = self.id;
        let voltar = move || {
            na_sessao_ja(id, |s| {
                let mut out = Vec::new();
                if s.monitores.recolocar(display, &mut out) {
                    s.enviar_todas(out);
                    s.abas();
                    s.desenhar_cursor();
                }
            });
        };
        j.on_voltar(voltar);
        j.window().on_close_requested(move || {
            voltar();
            CloseRequestResponse::HideWindow
        });
        j.on_mudar_tela_cheia(move |cheia| {
            na_sessao_ja(id, |s| s.mudar_tela_cheia(Some(display), cheia));
        });
        j.on_mouse_moveu(move |x, y| {
            na_sessao_ja(id, |s| s.mouse_moveu(Some(display), x, y));
        });
        j.on_mouse_botao(move |b, down, x, y| {
            na_sessao_ja(id, |s| s.mouse_botao(Some(display), b, down, x, y));
        });
        j.on_mouse_rolou(move |dx, dy| {
            na_sessao_ja(id, |s| s.mouse_rolou(dx, dy));
        });
        j.window()
            .on_winit_window_event(move |_, ev| teclado_da_janela(id, Some(display), ev));
        if let Err(e) = j.show() {
            eprintln!("taildesk: janela do monitor: {e}");
        }
        self.janelas.insert(display, j);
    }

    /// Redesenha o cursor do host em cima do vídeo da janela que mostra o monitor dele.
    fn desenhar_cursor(&mut self) {
        let local = if self.controla() { self.local } else { None };
        let desenho = self.cursor.desenho(local);
        let alvo = desenho.as_ref().map(|d| d.display_id);
        let no_principal = alvo.is_some() && alvo == self.monitores.ativo();
        if !no_principal {
            self.janela.set_cursor_visivel(false);
        }
        for (&d, j) in &self.janelas {
            if Some(d) != alvo {
                j.set_cursor_visivel(false);
            }
        }
        let Some(d) = desenho else { return };
        let Some(m) = self.monitores.monitor(d.display_id).cloned() else {
            return;
        };
        let area = if no_principal {
            (
                self.janela.get_area_largura(),
                self.janela.get_area_altura(),
            )
        } else if let Some(j) = self.janelas.get(&m.id) {
            (j.get_area_largura(), j.get_area_altura())
        } else {
            return;
        };
        let (aw, ah) = area;
        let (iw, ih) = (m.width.max(1) as f32, m.height.max(1) as f32);
        let escala = (aw / iw).min(ah / ih);
        let (ox, oy) = ((aw - iw * escala) / 2.0, (ah - ih * escala) / 2.0);
        let px = ox + f32::from(d.x) / 65535.0 * iw * escala;
        let py = oy + f32::from(d.y) / 65535.0 * ih * escala;
        let (hx, hy, imagem) = match d.forma {
            Some(f) => {
                let h = f.header;
                let img = self
                    .imagens_cursor
                    .entry(h.hash)
                    .or_insert_with(|| {
                        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                            &f.pixels,
                            u32::from(h.width),
                            u32::from(h.height),
                        );
                        Image::from_rgba8(buf)
                    })
                    .clone();
                (f32::from(h.hot_x), f32::from(h.hot_y), img)
            }
            None => (0.0, 0.0, seta()),
        };
        if no_principal {
            self.janela.set_cursor(imagem);
            self.janela.set_cursor_x(px - hx);
            self.janela.set_cursor_y(py - hy);
            self.janela.set_cursor_visivel(true);
        } else if let Some(j) = self.janelas.get(&m.id) {
            j.set_cursor(imagem);
            j.set_cursor_x(px - hx);
            j.set_cursor_y(py - hy);
            j.set_cursor_visivel(true);
        }
    }

    fn evento(&mut self, ev: EventoControlador) {
        let mut out = Vec::new();
        match ev {
            EventoControlador::Estado(s) => {
                let antes = self.ao_vivo();
                self.estado = s;
                match s {
                    ControllerState::Connecting => self
                        .janela
                        .set_etapa(format!("Encontrando {}…", self.host).into()),
                    ControllerState::AwaitingConsent { .. } => {
                        self.janela
                            .set_etapa(format!("Esperando {} aceitar…", self.host).into());
                        self.mostrar_senha();
                    }
                    ControllerState::Live { permissions } => {
                        self.janela.set_ao_vivo(true);
                        for j in self.janelas.values() {
                            j.set_ao_vivo(true);
                        }
                        self.janela.set_pede_senha(false);
                        self.janela
                            .set_atencao_segura(self.host_atencao && permissions.control);
                        self.som_permitido = permissions.audio;
                        self.janela.set_som_permitido(permissions.audio);
                        if permissions.clipboard
                            && let Some(saida) = self.saida.clone()
                        {
                            self.area.ligar(&self.janela, &self.rt, saida);
                        }
                        if !antes {
                            // Pede o vídeo do monitor principal, agora que pode.
                            self.monitores = UmPorVez::new();
                            self.monitores.seguir_mouse = self.prefs_monitores.seguir_mouse;
                            self.monitores.atualizar(&self.displays, &mut out);
                            match self.prefs_monitores.modo {
                                ModoMonitores::Abas => {}
                                ModoMonitores::Janelas => self.monitores.destacar_todos(&mut out),
                                ModoMonitores::Todos => self.todos_ao_conectar = true,
                            }
                            if self.som_ligado {
                                self.pedir_som(true);
                            }
                        }
                    }
                    ControllerState::Ended(r) => {
                        self.janela.set_ao_vivo(false);
                        self.janela.set_terminou(true);
                        for j in self.janelas.values() {
                            j.set_ao_vivo(false);
                            j.set_terminou(true);
                        }
                        self.janela.set_etapa(texto_fim(r, &self.host).into());
                        self.fim_senha(r);
                        self.saida = None;
                        self.area.desligar();
                        self.som = None;
                        travar(&self.recepcoes).clear();
                    }
                }
            }
            EventoControlador::Ack(a) => {
                self.host_tem_senha = a.password_enabled;
                self.host_atencao = a.secure_attention;
                self.mostrar_senha();
                if !a.host_name.is_empty() {
                    self.host = a.host_name.clone();
                    self.janela.set_host(self.host.as_str().into());
                }
                let remoto = a.keyboard.clone().unwrap_or_default();
                let t = taildesk_keyboard::effective_translation(
                    Mode::Auto,
                    &self.tag_local,
                    &remoto.layout_tag,
                );
                let mut km = Vec::new();
                self.teclado.set_translation(t, &mut km);
                let local = self.tag_local.clone();
                let remoto_txt = if remoto.layout_tag.is_empty() {
                    "?".to_owned()
                } else {
                    remoto.layout_tag.clone()
                };
                self.janela.set_teclado(
                    format!(
                        "⌨ {local} → {remoto_txt}{}",
                        if t == Translation::Physical {
                            " (físico)"
                        } else {
                            ""
                        }
                    )
                    .into(),
                );
                // Host antigo sem `encode_caps`: só H.264.
                self.codifica = if a.encode_caps.is_empty() {
                    vec![Codec::H264]
                } else {
                    a.encode_caps.iter().map(CodecCap::codec).collect()
                };
                self.preparar_seletor();
                // Antes de ao vivo só guarda a lista; o `StartVideo` sai quando liberar.
                self.displays.clone_from(&a.displays);
                let mut descartar = Vec::new();
                self.monitores.atualizar(&a.displays, &mut descartar);
                if self.ao_vivo() {
                    out = descartar;
                }
            }
            EventoControlador::Forma(f) => {
                self.cursor.forma_recebida(f);
            }
            EventoControlador::Arquivos(e) => self.painel.evento(&self.janela, e),
            EventoControlador::Mensagem(m) => match *m {
                Msg::DisplaysChanged(d) => {
                    self.displays.clone_from(&d.displays);
                    self.monitores.atualizar(&d.displays, &mut out);
                }
                Msg::CursorPos(p) => {
                    self.monitores.on_cursor(&p, &mut out);
                    self.cursor.on_pos(p);
                }
                Msg::CursorShapeRef(r) => self.cursor.on_shape_ref(r),
                Msg::CodecSelected(c) => self.iniciar_video(&c),
                Msg::VideoStats(v) => self.diagnostico.host(v),
                Msg::AudioSelected(a) => self.som_escolhido(&a),
                Msg::AudioStopped(a) => {
                    self.som = None;
                    let aviso = match AudioStopReason::try_from(a.reason) {
                        Ok(AudioStopReason::ByHost) => Some("desligou o som."),
                        Ok(AudioStopReason::NoPermission) => Some("não permite ouvir o som."),
                        Ok(AudioStopReason::DeviceError) => Some("não conseguiu capturar o som."),
                        _ => None,
                    };
                    if let Some(aviso) = aviso {
                        self.janela
                            .set_toast(format!("{} {aviso}", self.host).into());
                        self.som_ligado = false;
                        self.janela.set_som_ligado(false);
                    }
                }
                Msg::VideoStopped(v) => {
                    // `BY_CONTROLLER` confirma um `StopVideo` nosso (a recepção já parou ao
                    // mandar); se a pessoa já voltou a esse monitor, a recepção nova fica.
                    if v.reason != VideoStopReason::ByController as i32 {
                        self.parar_video(v.display_id);
                    }
                    self.monitores.on_video_stopped(&v, &mut out);
                }
                Msg::ChatMessage(c) => self.chat_recebido(c.text),
                Msg::PowerInfo(p) => self.lembrar_placas(p.ifaces),
                Msg::Error(e) if e.code == ErrorCode::TooManyStreams as i32 => {
                    // Monitor a mais numa janela própria: volta a ser aba.
                    if let Some(d) = e.display_id.filter(|&d| self.monitores.destacado(d)) {
                        self.monitores.recolocar(d, &mut out);
                        self.janela.set_toast(
                            format!(
                                "{} não consegue mandar mais monitores ao mesmo tempo.",
                                self.host
                            )
                            .into(),
                        );
                    }
                }
                _ => {}
            },
        }
        self.enviar_todas(out);
        self.abas();
        self.desenhar_cursor();
        self.painel.estado(&self.janela, &self.estado);
        if std::mem::take(&mut self.todos_ao_conectar) {
            self.usar_todos(false);
        }
    }

    /// Guarda as placas de rede do host, para acordá-lo quando estiver desligado (Wake on LAN).
    fn lembrar_placas(&mut self, ifaces: Vec<taildesk_proto::control::LanIface>) {
        let Some(node) = self.node.clone() else {
            return;
        };
        let mut c = config::ler();
        if c.energia.get(&node) == Some(&ifaces) {
            return;
        }
        c.energia.insert(node, ifaces);
        if let Err(e) = config::gravar(&c) {
            eprintln!("taildesk: não foi possível gravar as placas de rede do host: {e}");
        }
    }

    /// Guarda a preferência de monitores para este host (vale na próxima conexão a ele).
    fn lembrar_monitores(&mut self, f: impl FnOnce(&mut PrefsMonitores)) {
        f(&mut self.prefs_monitores);
        let Some(node) = self.node.clone() else {
            return;
        };
        let mut c = config::ler();
        c.monitores_host.insert(node, self.prefs_monitores);
        if let Err(e) = config::gravar(&c) {
            eprintln!("taildesk: não foi possível gravar a preferência de monitores: {e}");
        }
    }

    /// Botão "Seguir o mouse" da sessão.
    fn seguir_mouse(&mut self, sim: bool) {
        self.monitores.seguir_mouse = sim;
        self.lembrar_monitores(|p| p.seguir_mouse = sim);
    }

    /// `onde` = `None` na janela da sessão, `Some(display)` na janela de um destacado.
    fn tecla(&mut self, onde: Option<u32>, hid: Hid, down: bool) -> bool {
        if taildesk_keyboard::is_modifier(hid) {
            self.mods_presos.retain(|&h| h != hid);
            if down {
                self.mods_presos.push(hid);
            }
        }
        if !down && self.engolida == Some(hid) {
            self.engolida = None;
            return true;
        }
        if down && atalho_tela_cheia(hid, self.mods()) {
            self.engolida = Some(hid);
            self.alternar_tela_cheia(onde);
            return true;
        }
        // Escrevendo no chat: a tecla vai para o campo, não para o host.
        if onde.is_none() && self.chat_digitando && self.janela.get_chat_aberto() {
            return false;
        }
        if down && let Some(a) = atalho(hid, self.mods()) {
            let mut out = Vec::new();
            if self.monitores.aplicar(a, &mut out) {
                self.enviar_todas(out);
                self.abas();
            }
            return true;
        }
        if !self.controla() {
            return false;
        }
        let mut km = Vec::new();
        let mods = self.mods();
        self.teclado.key(hid, down, mods, &mut km);
        for k in km {
            self.enviar(k.to_proto());
        }
        true
    }

    /// Entra ou sai da tela cheia na janela da sessão (`None`) ou na de um destacado. Ao entrar,
    /// mostra por alguns segundos como sair.
    fn mudar_tela_cheia(&mut self, onde: Option<u32>, sim: bool) {
        if !sim && self.todos {
            // Sair da tela cheia em qualquer janela sai do modo inteiro.
            self.sair_de_todos();
            return;
        }
        match onde {
            None => {
                self.janela.set_tela_cheia(sim);
                self.janela.set_dica_tela_cheia(sim);
                self.janela.window().set_fullscreen(sim);
            }
            Some(d) => {
                if let Some(j) = self.janelas.get(&d) {
                    j.set_tela_cheia(sim);
                    j.set_dica_tela_cheia(sim);
                    j.window().set_fullscreen(sim);
                }
            }
        }
    }

    /// "Usar todos os meus monitores": um monitor do host em tela cheia em cada monitor local,
    /// na ordem de posição dos dois lados (`13-multimonitor.md` §2.2).
    fn usar_todos(&mut self, pelo_botao: bool) {
        let mut locais = self
            .janela
            .window()
            .with_winit_window(|w| w.available_monitors().collect::<Vec<_>>())
            .unwrap_or_default();
        locais.sort_by_key(|m| (m.position().x, m.position().y));
        let mut out = Vec::new();
        let alvo = self.monitores.usar_todos(locais.len(), &mut out);
        if alvo.len() < 2 {
            // Ao conectar (preferência), um monitor só de um dos lados fica nas abas sem aviso.
            if pelo_botao {
                self.janela
                    .set_toast("Este computador tem um monitor só: use a tela cheia.".into());
            }
            self.enviar_todas(out);
            return;
        }
        self.enviar_todas(out);
        if pelo_botao {
            self.lembrar_monitores(|p| p.modo = ModoMonitores::Todos);
        }
        self.todos = true;
        self.janela.set_todos_monitores(true);
        self.abas();
        self.desenhar_cursor();
        let pares: Vec<_> = alvo.into_iter().zip(locais).collect();
        self.tela_cheia_nos_locais(pares, 10);
    }

    /// Põe cada janela em tela cheia no monitor local dela. A janela de um destacado recém-aberto
    /// pode ainda não existir no winit: tenta de novo em seguida.
    fn tela_cheia_nos_locais(
        &mut self,
        pares: Vec<(u32, winit::monitor::MonitorHandle)>,
        tentativas: u32,
    ) {
        if !self.todos {
            return;
        }
        let mut faltam = Vec::new();
        for (d, local) in pares {
            let na_sessao = self.monitores.ativo() == Some(d);
            let janela = if na_sessao {
                Some(self.janela.window())
            } else {
                self.janelas.get(&d).map(|j| j.window())
            };
            let Some(janela) = janela else { continue };
            let pronto = janela
                .with_winit_window(|w| {
                    w.set_fullscreen(Some(winit::window::Fullscreen::Borderless(Some(
                        local.clone(),
                    ))));
                })
                .is_some();
            if !pronto {
                faltam.push((d, local));
                continue;
            }
            if na_sessao {
                self.janela.set_tela_cheia(true);
            } else if let Some(j) = self.janelas.get(&d) {
                j.set_tela_cheia(true);
            }
        }
        if !faltam.is_empty() && tentativas > 0 {
            let id = self.id;
            slint::Timer::single_shot(Duration::from_millis(100), move || {
                na_sessao_ja(id, |s| s.tela_cheia_nos_locais(faltam, tentativas - 1));
            });
        }
    }

    /// Sai de "Usar todos os meus monitores": as janelas dos destacados fecham e tudo volta
    /// às abas na janela da sessão.
    fn sair_de_todos(&mut self) {
        self.todos = false;
        self.lembrar_monitores(|p| p.modo = ModoMonitores::Abas);
        self.janela.set_todos_monitores(false);
        let mut out = Vec::new();
        self.monitores.recolocar_todos(&mut out);
        self.enviar_todas(out);
        self.mudar_tela_cheia(None, false);
        self.abas();
        self.desenhar_cursor();
    }

    fn alternar_tela_cheia(&mut self, onde: Option<u32>) {
        let agora = match onde {
            None => self.janela.get_tela_cheia(),
            Some(d) => self.janelas.get(&d).is_some_and(|j| j.get_tela_cheia()),
        };
        self.mudar_tela_cheia(onde, !agora);
    }

    /// O campo do chat ganhou ou perdeu o foco. Ao ganhar, solta no host o que estava preso,
    /// como quando a janela perde o foco.
    fn chat_digitando(&mut self, sim: bool) {
        self.chat_digitando = sim;
        if sim {
            self.foco_perdido();
        }
    }

    /// A janela da sessão (`onde = None`) ou a de um destacado ganhou o foco: o monitor dela
    /// passa a `Focused` e os outros a `Visible` (o host corta FPS e taxa deles).
    fn focou(&mut self, onde: Option<u32>) {
        let mut out = Vec::new();
        if self.monitores.focar(onde, &mut out) {
            self.enviar_todas(out);
        }
    }

    fn foco_perdido(&mut self) {
        self.mods_presos.clear();
        if self.controla() {
            let mut km = Vec::new();
            self.teclado.focus_lost(&mut km);
            for k in km {
                self.enviar(k.to_proto());
            }
            self.enviar(KeyMsg::ReleaseAll.to_proto());
        }
    }

    /// Mouse sobre o vídeo da janela da sessão (`onde = None`) ou da janela do destacado.
    fn mouse_moveu(&mut self, onde: Option<u32>, x: f32, y: f32) {
        let prender = self.botoes != 0;
        let ponto = match onde {
            None => {
                let area = (
                    self.janela.get_area_largura(),
                    self.janela.get_area_altura(),
                );
                self.monitores.ponto(area, (x, y), prender)
            }
            Some(d) => self.janelas.get(&d).and_then(|j| {
                let area = (j.get_area_largura(), j.get_area_altura());
                self.monitores.ponto_destacado(d, area, (x, y), prender)
            }),
        };
        self.local = ponto;
        if let Some((display_id, x, y)) = ponto
            && self.controla()
        {
            self.enviar(Msg::MouseMove(MouseMove {
                pos: Some(mouse_move::Pos::Abs(AbsPos {
                    display_id,
                    x: x.into(),
                    y: y.into(),
                })),
            }));
        }
        self.desenhar_cursor();
    }

    fn mouse_botao(
        &mut self,
        onde: Option<u32>,
        b: PointerEventButton,
        down: bool,
        x: f32,
        y: f32,
    ) {
        let botao = match b {
            PointerEventButton::Left => Button::Left,
            PointerEventButton::Right => Button::Right,
            PointerEventButton::Middle => Button::Middle,
            PointerEventButton::Back => Button::Back,
            PointerEventButton::Forward => Button::Forward,
            _ => return,
        };
        let bit = 1u8 << (botao as i32);
        if down {
            self.botoes |= bit;
        } else {
            self.botoes &= !bit;
        }
        self.mouse_moveu(onde, x, y);
        if self.controla() && (self.local.is_some() || !down) {
            self.enviar(Msg::MouseButton(MouseButton {
                button: botao.into(),
                down,
            }));
        }
    }

    fn mouse_rolou(&mut self, dx: f32, dy: f32) {
        if self.controla() && self.local.is_some() {
            // Slint: positivo = para cima/esquerda; no fio, positivo = para baixo/direita.
            self.enviar(Msg::Scroll(Scroll {
                dx: -dx.round() as i32,
                dy: -dy.round() as i32,
                precise: true,
            }));
        }
    }
}

/// Teclado pelo código físico, antes do Slint (Tab, Alt e atalhos vão para o host), na janela
/// da sessão e nas dos destacados. Perder o foco solta as teclas.
fn teclado_da_janela(
    id: IdLocal,
    onde: Option<u32>,
    ev: &winit::event::WindowEvent,
) -> EventResult {
    match ev {
        winit::event::WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } => {
            let Some(hid) = hid_de(event.physical_key) else {
                return EventResult::Propagate;
            };
            let down = event.state.is_pressed();
            let consumiu = na_sessao_ja(id, |s| s.tecla(onde, hid, down)).unwrap_or(false);
            if consumiu {
                EventResult::PreventDefault
            } else {
                EventResult::Propagate
            }
        }
        winit::event::WindowEvent::Focused(false) => {
            na_sessao_ja(id, SessaoUi::foco_perdido);
            EventResult::Propagate
        }
        winit::event::WindowEvent::Focused(true) => {
            na_sessao_ja(id, |s| s.focou(onde));
            EventResult::Propagate
        }
        _ => EventResult::Propagate,
    }
}

/// Seta padrão enquanto a forma do host não chega.
fn seta() -> Image {
    thread_local! {
        static SETA: Image = {
            const L: u32 = 12;
            const A: u32 = 19;
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(L, A);
            let px = buf.make_mut_slice();
            for y in 0..A {
                for x in 0..L {
                    let dentro = x <= y && x + y / 3 < 12 && y < 17;
                    let borda = dentro && (x == 0 || x == y || x + y / 3 == 11 || y == 16);
                    px[(y * L + x) as usize] = if borda {
                        Rgba8Pixel { r: 0, g: 0, b: 0, a: 255 }
                    } else if dentro {
                        Rgba8Pixel { r: 255, g: 255, b: 255, a: 255 }
                    } else {
                        Rgba8Pixel { r: 0, g: 0, b: 0, a: 0 }
                    };
                }
            }
            Image::from_rgba8(buf)
        };
    }
    SETA.with(Image::clone)
}

/// Sessões abertas neste controlador.
#[derive(Default)]
pub struct Controlador {
    sessoes: RefCell<HashMap<IdLocal, SessaoUi>>,
    proxima: std::cell::Cell<IdLocal>,
}

impl std::fmt::Debug for Controlador {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Controlador").finish_non_exhaustive()
    }
}

/// Roda `f` na sessão `id`, na thread da interface.
fn na_sessao(id: IdLocal, f: impl FnOnce(&mut SessaoUi) + Send + 'static) {
    no_app(move |app| {
        if let Some(s) = app.controlador.sessoes.borrow_mut().get_mut(&id) {
            f(s);
        }
    });
}

/// Igual a [`na_sessao`], já na thread da interface (callbacks do Slint e do winit).
fn na_sessao_ja<R>(id: IdLocal, f: impl FnOnce(&mut SessaoUi) -> R) -> Option<R> {
    crate::com_app(|app| app.controlador.sessoes.borrow_mut().get_mut(&id).map(f)).flatten()
}

impl Controlador {
    /// Alguma janela de sessão aberta.
    pub fn ativa(&self) -> bool {
        !self.sessoes.borrow().is_empty()
    }

    /// "Conectar" num dispositivo da lista.
    pub fn conectar(
        &self,
        rt: &tokio::runtime::Handle,
        nome: String,
        ip: String,
        senha: Option<SenhaDigitada>,
    ) {
        let Ok(ip) = ip.parse::<IpAddr>() else {
            crate::avisar(format!("{nome} não tem IP na tailnet."));
            return;
        };
        let janela = match JanelaSessao::new() {
            Ok(j) => j,
            Err(e) => {
                crate::avisar(format!("Não foi possível abrir a janela da sessão: {e}"));
                return;
            }
        };
        let id = self.proxima.get() + 1;
        self.proxima.set(id);
        janela.set_host(nome.as_str().into());
        janela.set_etapa(format!("Encontrando {nome}…").into());

        janela.on_desconectar(move || fechar(id));
        janela.on_entrar_com_senha(move |senha, salvar| {
            let senha = SenhaDigitada {
                senha: senha.to_string(),
                salvar,
            };
            no_app(move |app| {
                let Some((nome, ip)) = app
                    .controlador
                    .sessoes
                    .borrow()
                    .get(&id)
                    .map(|s| s.conexao.clone())
                else {
                    return;
                };
                fechar(id);
                app.controlador
                    .conectar(&app.rt, nome, ip.to_string(), Some(senha));
            });
        });
        janela.window().on_close_requested(move || {
            fechar(id);
            CloseRequestResponse::HideWindow
        });
        janela.on_ctrl_alt_del(move || {
            na_sessao_ja(id, |s| {
                s.enviar(Msg::SecureAttention(
                    taildesk_proto::control::SecureAttention {},
                ));
            });
        });
        janela.on_som_mudou(move |ligar| {
            na_sessao_ja(id, |s| s.pedir_som(ligar));
        });
        janela.on_destacar_aba(move |i| {
            na_sessao_ja(id, |s| {
                let abas = s.monitores.abas();
                if let Some(a) = abas.get(i as usize) {
                    let mut out = Vec::new();
                    if s.monitores.destacar(a.display_id, &mut out) {
                        s.enviar_todas(out);
                        s.abas();
                        s.desenhar_cursor();
                    }
                }
            });
        });
        janela.on_trocar_aba(move |i| {
            na_sessao_ja(id, |s| {
                let abas = s.monitores.abas();
                if let Some(a) = abas.get(i as usize) {
                    let mut out = Vec::new();
                    if s.monitores.trocar(a.display_id, &mut out) {
                        s.enviar_todas(out);
                        s.abas();
                        s.desenhar_cursor();
                    }
                }
            });
        });
        janela.on_mouse_moveu(move |x, y| {
            na_sessao_ja(id, |s| s.mouse_moveu(None, x, y));
        });
        janela.on_mouse_botao(move |b, down, x, y| {
            na_sessao_ja(id, |s| s.mouse_botao(None, b, down, x, y));
        });
        janela.on_mouse_rolou(move |dx, dy| {
            na_sessao_ja(id, |s| s.mouse_rolou(dx, dy));
        });
        janela.on_mudar_tela_cheia(move |sim| {
            na_sessao_ja(id, |s| s.mudar_tela_cheia(None, sim));
        });
        janela.on_usar_todos_monitores(move || {
            na_sessao_ja(id, |s| s.usar_todos(true));
        });
        janela.on_seguir_mouse_mudou(move |sim| {
            na_sessao_ja(id, |s| s.seguir_mouse(sim));
        });
        janela.on_chat_digitando(move |sim| {
            na_sessao_ja(id, |s| s.chat_digitando(sim));
        });
        janela.on_enviar_chat(move |texto| {
            let texto = texto.to_string();
            if texto.is_empty() {
                return;
            }
            na_sessao_ja(id, |s| {
                s.enviar(Msg::ChatMessage(taildesk_proto::control::ChatMessage {
                    text: texto.clone(),
                }));
                s.chat.push(MensagemChat {
                    eu: true,
                    texto: texto.into(),
                });
                s.desenhar_chat();
            });
        });
        janela.on_codec_mudou(move |i| {
            na_sessao_ja(id, |s| s.mudar_qualidade(Some(i as usize), None));
        });
        janela.on_taxa_mudou(move |i| {
            na_sessao_ja(id, |s| s.mudar_qualidade(None, Some(i as usize)));
        });
        arquivos::ligar_callbacks(&janela, id);
        // Teclado pelo código físico, antes do Slint (Tab, Alt e atalhos vão para o host).
        janela
            .window()
            .on_winit_window_event(move |_, ev| match ev {
                winit::event::WindowEvent::KeyboardInput { .. }
                | winit::event::WindowEvent::Focused(_) => teclado_da_janela(id, None, ev),
                // Arrastar arquivos do sistema (Windows e X11; o Wayland vem por `ligar_soltar`).
                winit::event::WindowEvent::HoveredFile(_) => {
                    na_sessao_ja(id, |s| s.painel.arrastando(&s.janela, true));
                    EventResult::Propagate
                }
                winit::event::WindowEvent::HoveredFileCancelled => {
                    na_sessao_ja(id, |s| s.painel.arrastando(&s.janela, false));
                    EventResult::Propagate
                }
                winit::event::WindowEvent::DroppedFile(p) => {
                    let p = p.clone();
                    na_sessao_ja(id, |s| s.painel.soltou(&s.janela, vec![p]));
                    EventResult::Propagate
                }
                _ => EventResult::Propagate,
            });
        if let Err(e) = janela.show() {
            crate::avisar(format!("Não foi possível abrir a janela da sessão: {e}"));
            return;
        }

        let (keymap, os_layout_id) = teclado_local();
        let tag_local = taildesk_keyboard::layout_tag(&os_layout_id);
        let tem_altgr = keymap
            .keys
            .iter()
            .any(|(_, l, _)| matches!(l, Level::AltGr | Level::ShiftAltGr));
        let info = KeyboardInfo {
            layout_tag: tag_local.clone(),
            os_layout_id,
            extra_hid: Vec::new(),
            source: KeyboardSource::Hardware.into(),
        };
        let (fechar_tx, fechar_rx) = oneshot::channel();
        let (video, monitores) = {
            let c = config::ler();
            (c.video, c.monitores)
        };
        let recepcoes = Recepcoes::default();
        let contadores = Arc::new(Contadores::default());
        let entrada_area = area::Entrada::default();
        let som_destino = crate::som::Destino::default();
        self.sessoes.borrow_mut().insert(
            id,
            SessaoUi {
                id,
                janela,
                host: nome.clone(),
                saida: None,
                fechar: Some(fechar_tx),
                estado: ControllerState::Connecting,
                monitores: UmPorVez::new(),
                displays: Vec::new(),
                cursor: CursorControlador::new(),
                imagens_cursor: HashMap::new(),
                teclado: Controller::new(keymap, Translation::Hybrid),
                tag_local,
                tem_altgr,
                mods_presos: Vec::new(),
                local: None,
                botoes: 0,
                painel: arquivos::Painel::new(id, rt.clone()),
                recepcoes: recepcoes.clone(),
                telas: HashMap::new(),
                mostrado: None,
                janelas: HashMap::new(),
                ultimas: HashMap::new(),
                contadores: contadores.clone(),
                diagnostico: Diagnostico::default(),
                decodifica: Vec::new(),
                codifica: Vec::new(),
                qualidade: QualityPrefs {
                    codec: video.codec.into(),
                    bitrate_kbps: video.taxa_kbps,
                    ..QualityPrefs::default()
                },
                nivel: Nivel::Medindo,
                relay: false,
                area: area::Area::new(entrada_area.clone()),
                rt: rt.clone(),
                conexao: (nome.clone(), ip),
                host_tem_senha: false,
                host_atencao: false,
                senha_usada: OrigemSenha::Nenhuma,
                som: None,
                som_destino: som_destino.clone(),
                som_ligado: true,
                som_permitido: false,
                chat: Vec::new(),
                chat_digitando: false,
                engolida: None,
                todos: false,
                node: None,
                prefs_monitores: monitores,
                todos_ao_conectar: false,
            },
        );
        arquivos::ligar_soltar(id, 50);
        rt.spawn(rodar(
            id,
            nome,
            ip,
            info,
            Midia {
                recepcoes,
                contadores,
                area: entrada_area,
                som: som_destino,
            },
            senha,
            fechar_rx,
        ));
    }
}

/// Desconectar (ou cancelar a espera) e fechar a janela.
fn fechar(id: IdLocal) {
    no_app(move |app| {
        if let Some(mut s) = app.controlador.sessoes.borrow_mut().remove(&id) {
            s.foco_perdido();
            if let Some(f) = s.fechar.take() {
                let _ = f.send(());
            }
            for j in s.janelas.values() {
                let _ = j.hide();
            }
            let _ = s.janela.hide();
        }
    });
}

/// O que a task da sessão entrega sem passar pela thread da interface.
struct Midia {
    recepcoes: Recepcoes,
    contadores: Arc<Contadores>,
    area: area::Entrada,
    som: crate::som::Destino,
}

/// Conecta e repassa os eventos à janela até a sessão acabar ou ser fechada.
async fn rodar(
    id: IdLocal,
    nome: String,
    ip: IpAddr,
    teclado: KeyboardInfo,
    midia: Midia,
    digitada: Option<SenhaDigitada>,
    mut fechar_rx: oneshot::Receiver<()>,
) {
    let Midia {
        recepcoes,
        contadores,
        area: entrada_area,
        som,
    } = midia;
    let remoto = SocketAddr::new(ip, PORTA);
    // Quem é o host na tailnet: o fingerprint fica ligado ao `node_stable_id` (TOFU).
    let overlay = SystemOverlay::new(LocalApi::default());
    let node = overlay
        .identify(remoto)
        .await
        .ok()
        .map(|p| p.node_stable_id);
    {
        // Preferência de monitores lembrada para este host (antes de ficar ao vivo).
        let node = node.clone();
        let prefs = config::ler().monitores_de(node.as_deref());
        na_sessao(id, move |s| {
            s.node = node;
            s.prefs_monitores = prefs;
            s.janela.set_seguir_mouse(prefs.seguir_mouse);
        });
    }
    let conhecido = node
        .as_ref()
        .and_then(|n| config::ler().hosts.get(n).copied());
    let pin = conhecido.map_or(Pin::FirstContact, Pin::Sha256);
    // H.264 sempre; HEVC e AV1 quando há decoder de hardware (abre decoders para testar).
    let decodifica: Vec<Codec> =
        tokio::task::spawn_blocking(taildesk_codec::codecs_para_decodificar)
            .await
            .unwrap_or_else(|_| vec![CodecVideo::H264])
            .into_iter()
            .map(preferencias::codec_proto)
            .collect();
    let decode_caps = decodifica
        .iter()
        .map(|&c| CodecCap {
            codec: c.into(),
            ..CodecCap::default()
        })
        .collect();
    // Antes do `HelloAck`, que monta o seletor com os dois lados.
    na_sessao(id, move |s| s.decodifica = decodifica);
    // Senha de acesso: a digitada agora ou a salva para este host.
    let salvar = digitada.as_ref().is_some_and(|d| d.salvar);
    let (senha, origem) = match (digitada, &node) {
        (Some(d), _) => (d.senha, OrigemSenha::Digitada),
        (None, Some(n)) => {
            let nome_segredo = segredo_senha(n);
            let salva = tokio::task::spawn_blocking(move || {
                taildesk_platform::segredos::ler(&nome_segredo)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .and_then(|b| String::from_utf8(b).ok());
            match salva {
                Some(s) => (s, OrigemSenha::Salva),
                None => (String::new(), OrigemSenha::Nenhuma),
            }
        }
        (None, None) => (String::new(), OrigemSenha::Nenhuma),
    };
    na_sessao(id, move |s| s.senha_usada = origem);
    // Guardada só depois que o host aceitar.
    let mut guardar = (salvar && origem == OrigemSenha::Digitada)
        .then(|| node.clone().map(|n| (segredo_senha(&n), senha.clone())))
        .flatten();
    let hello = Hello {
        app_version: env!("CARGO_PKG_VERSION").into(),
        platform: Some(Platform {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            device_model: String::new(),
        }),
        features: vec![
            Feature::Files.into(),
            Feature::MultiDisplay.into(),
            Feature::Clipboard.into(),
            Feature::Audio.into(),
        ],
        decode_caps,
        keyboard: Some(teclado),
        password: senha,
        client_kind: ClientKind::Desktop.into(),
        ..Hello::default()
    };
    let falhou = |texto: String| {
        na_sessao(id, move |s| {
            s.janela.set_terminou(true);
            s.janela.set_etapa(texto.into());
        });
    };
    let endpoint = match client_endpoint(remoto) {
        Ok(e) => e,
        Err(e) => return falhou(format!("Não foi possível abrir a conexão: {e}")),
    };
    let conectar = Sessao::conectar(&endpoint, remoto, pin, hello, &nome);
    let (sessao, mut eventos) = tokio::select! {
        r = conectar => match r {
            Ok(v) => v,
            Err(e) if conhecido.is_some() => {
                return falhou(format!(
                    "Não foi possível conectar a {nome}. Se o TailDesk de lá foi reinstalado, \
                     a identidade dele mudou ({e})."
                ));
            }
            Err(e) => {
                return falhou(format!(
                    "Não foi possível conectar a {nome}. O TailDesk está aberto lá? ({e})"
                ));
            }
        },
        _ = &mut fechar_rx => return,
    };
    if conhecido.is_none()
        && let (Some(n), Some(fp)) = (node, sessao.fingerprint())
    {
        let mut c = config::ler();
        c.hosts.insert(n, fp);
        if let Err(e) = config::gravar(&c) {
            eprintln!("taildesk: não foi possível gravar o host conhecido: {e}");
        }
    }
    let saida = sessao.saida();
    let servico = sessao.arquivos().clone();
    na_sessao(id, move |s| {
        s.saida = Some(saida);
        s.area.arquivos(Arc::new(servico.clone()));
        s.painel.ligar(servico);
    });
    let conn = sessao.conexao().clone();
    let datagramas = tokio::spawn(ler_datagramas(
        conn.clone(),
        recepcoes.clone(),
        contadores,
        som,
    ));
    let saida_relatorio = sessao.saida();
    // Rota pelo Tailscale (direta ou DERP), em segundo plano: o `ping` disco pode demorar.
    let rota = Arc::new(Mutex::new(None));
    let tarefa_rota = tokio::spawn({
        let rota = rota.clone();
        async move {
            let mut t = tokio::time::interval(INTERVALO_ROTA);
            loop {
                t.tick().await;
                let p = overlay.path(ip).await;
                *rota
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(p);
            }
        }
    });
    let mut diag = tokio::time::interval(INTERVALO_DIAGNOSTICO);
    let mut relatorio = tokio::time::interval(INTERVALO_RELATORIO);
    relatorio.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            ev = eventos.recv() => match ev {
                Some(EventoControlador::Mensagem(m)) if area::e_da_area(&m) => {
                    match entrada_area.atual() {
                        Some(tx) => {
                            let _ = tx.send(*m).await;
                        }
                        None => {
                            if let Some(r) = clipboard::sem_sistema(&m) {
                                sessao.enviar(r).await;
                            }
                        }
                    }
                }
                Some(ev) => {
                    if let EventoControlador::Estado(ControllerState::Live { .. }) = &ev
                        && let Some((nome_segredo, senha)) = guardar.take()
                    {
                        tokio::task::spawn_blocking(move || {
                            if let Err(e) =
                                taildesk_platform::segredos::gravar(&nome_segredo, senha.as_bytes())
                            {
                                eprintln!("taildesk: não foi possível salvar a senha: {e}");
                            }
                        });
                    }
                    na_sessao(id, move |s| s.evento(ev));
                }
                None => break,
            },
            _ = relatorio.tick() => {
                let agora = std::time::Instant::now();
                let relatos: Vec<_> = travar(&recepcoes)
                    .values_mut()
                    .map(|(display, r)| r.relatorio(*display, agora))
                    .collect();
                for r in relatos {
                    // Fila cheia perde este; o próximo vem em 250 ms.
                    let _ = saida_relatorio.try_send(Control {
                        msg: Some(Msg::ReceiverReport(r)),
                    });
                }
            }
            _ = diag.tick() => {
                let rede = Rede {
                    rtt: conn.rtt(),
                    rota: rota.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
                };
                na_sessao(id, move |s| s.atualizar_diagnostico(rede));
            }
            _ = &mut fechar_rx => break,
        }
    }
    tarefa_rota.abort();
    datagramas.abort();
    sessao.encerrar().await;
    drop(endpoint);
}
