//! Envio de vídeo de um monitor no host: captura → I420 → encoder → datagramas.
//!
//! A captura entrega cada quadro com [`EnvioVideo::entregar`], que copia a imagem para um buffer
//! "latest-wins" e volta; uma thread por monitor codifica o quadro mais recente, corta em
//! datagramas e envia pela [`SaidaDatagramas`]. Quadro que chega enquanto o anterior codifica
//! substitui o que esperava. Nada aloca por quadro depois do primeiro.
//!
//! O laço lento ([`crate::escada`]) pode baixar a resolução e o FPS a quente
//! ([`EnvioVideo::ajustar_formato`]): a imagem é reduzida aqui, antes do encoder, que reabre no
//! tamanho novo e começa com um quadro-chave.
//!
//! Um envio pode ficar **pausado** ([`EnvioVideo::pausar`]): guarda o quadro mais recente sem
//! codificar nada, com o encoder aberto. Ao retomar ([`EnvioVideo::retomar`]), sai um
//! quadro-chave na hora, do quadro guardado ou, sem quadro novo, do último que saiu. É o que deixa
//! a troca de monitor no controlador instantânea (`13-multimonitor.md` §3).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use taildesk_codec::{OrdemRgb, QuadroRgb, TipoQuadro, VideoEncoder};

use super::fragmentos::Fragmentador;
use super::reducao::Reducao;
use crate::escada::escalar;

/// Para onde vão os datagramas (a conexão QUIC, em produção).
pub trait SaidaDatagramas: Send {
    /// `max_datagram_size()` atual; `None` = o peer não aceita datagramas.
    fn max_datagrama(&self) -> Option<usize>;
    fn enviar(&mut self, datagrama: &[u8]);
    /// Bytes enviados que ainda esperam a vez de sair (a fila de datagramas do quinn).
    fn na_fila(&self) -> usize {
        0
    }
}

/// Fila que faz o envio pular o próximo quadro: 100 ms na taxa atual, no mínimo 64 KiB. Sem
/// isso, numa rede mais lenta que o encoder, a fila do quinn cresce e a imagem chega segundos
/// atrasada; pulando antes do encode, a cadeia de referências não quebra.
fn fila_maxima(bps: u32) -> usize {
    (bps as usize / 8 / 10).max(64 * 1024)
}

/// Parâmetros do envio de um monitor.
#[derive(Clone, Copy, Debug)]
pub struct ConfigEnvio {
    /// `stream_id` anunciado no `CodecSelected`.
    pub stream_id: u8,
    /// Teto de quadros por segundo; a captura pode entregar mais.
    pub fps_max: f32,
    /// Tela útil do controlador móvel (`Hello.viewport`): a imagem nunca sai maior que ela,
    /// em qualquer degrau do laço lento (MF-82).
    pub viewport: Option<taildesk_proto::control::Viewport>,
}

/// Contadores do envio, para a aba de teste de conexão e para a CLI.
#[derive(Debug, Default)]
pub struct EstatisticasEnvio {
    pub quadros: AtomicU64,
    pub chaves: AtomicU64,
    /// Quadros que o controle de taxa pulou ou que um quadro mais novo substituiu.
    pub pulados: AtomicU64,
    pub bytes: AtomicU64,
    pub datagramas: AtomicU64,
    pub erros: AtomicU64,
    /// Dos pulados, os que a fila de envio cheia segurou.
    pub fila_cheia: AtomicU64,
    /// Soma dos tempos de conversão + encode, em µs.
    pub encode_us: AtomicU64,
    /// Tamanho do último quadro codificado: largura nos 32 bits altos, altura nos baixos.
    pub tamanho: AtomicU64,
    /// Tamanho do último quadro capturado (antes da redução), no mesmo formato.
    pub captura: AtomicU64,
}

impl EstatisticasEnvio {
    /// (largura, altura) do último quadro codificado; (0, 0) antes do primeiro.
    pub fn tamanho(&self) -> (u32, u32) {
        separar(self.tamanho.load(Ordering::Relaxed))
    }

    /// (largura, altura) da captura; (0, 0) antes do primeiro quadro.
    pub fn captura(&self) -> (u32, u32) {
        separar(self.captura.load(Ordering::Relaxed))
    }
}

fn juntar(largura: u32, altura: u32) -> u64 {
    u64::from(largura) << 32 | u64::from(altura)
}

fn separar(t: u64) -> (u32, u32) {
    ((t >> 32) as u32, t as u32)
}

#[derive(Debug, Default)]
struct Pendente {
    buf: Vec<u8>,
    largura: u32,
    altura: u32,
    ordem: Option<OrdemRgb>,
    novo: bool,
    chave: bool,
    bitrate: Option<u32>,
    /// Novo degrau do laço lento: altura máxima do lado menor (`0` = nativa) e FPS.
    formato: Option<(u32, f32)>,
    /// Guarda os quadros sem codificar ([`EnvioVideo::pausar`]).
    pausado: bool,
    /// Ao retomar sem quadro novo, codifica de novo o último que saiu.
    repetir: bool,
    parar: bool,
}

#[derive(Debug, Default)]
struct Compartilhado {
    pendente: Mutex<Pendente>,
    cv: Condvar,
}

impl Compartilhado {
    fn travar(&self) -> MutexGuard<'_, Pendente> {
        self.pendente.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Envio de vídeo de um monitor; parar = soltar.
#[derive(Debug)]
pub struct EnvioVideo {
    compartilhado: Arc<Compartilhado>,
    estatisticas: Arc<EstatisticasEnvio>,
    thread: Option<JoinHandle<()>>,
}

impl EnvioVideo {
    /// Começa o envio. O primeiro quadro sai como quadro-chave.
    pub fn iniciar(
        config: ConfigEnvio,
        encoder: Box<dyn VideoEncoder>,
        saida: Box<dyn SaidaDatagramas>,
    ) -> std::io::Result<Self> {
        let compartilhado = Arc::new(Compartilhado::default());
        let estatisticas = Arc::new(EstatisticasEnvio::default());
        let thread = std::thread::Builder::new()
            .name(format!("taildesk-envio-{}", config.stream_id))
            .spawn({
                let c = compartilhado.clone();
                let e = estatisticas.clone();
                move || laco(config, encoder, saida, &c, &e)
            })?;
        Ok(EnvioVideo {
            compartilhado,
            estatisticas,
            thread: Some(thread),
        })
    }

    /// Entrega um quadro capturado (copia e volta). Imagem inválida é ignorada.
    pub fn entregar(&self, q: &QuadroRgb<'_>) {
        if !q.valido() {
            return;
        }
        let linha = q.largura as usize * 4;
        let mut p = self.compartilhado.travar();
        if p.novo && !p.pausado {
            self.estatisticas.pulados.fetch_add(1, Ordering::Relaxed);
        }
        p.buf.resize(linha * q.altura as usize, 0);
        for (y, dst) in p.buf.chunks_exact_mut(linha).enumerate() {
            dst.copy_from_slice(&q.dados[y * q.stride..y * q.stride + linha]);
        }
        p.largura = q.largura;
        p.altura = q.altura;
        p.ordem = Some(q.ordem);
        p.novo = true;
        drop(p);
        self.compartilhado.cv.notify_one();
    }

    /// O próximo quadro sai como quadro-chave (`RequestKeyframe`, `PictureLoss`).
    pub fn pedir_chave(&self) {
        self.compartilhado.travar().chave = true;
    }

    /// Para de codificar, sem fechar o encoder: [`Self::entregar`] continua guardando o quadro
    /// mais recente (a captura pode entregar menos vezes, só para ele não envelhecer).
    pub fn pausar(&self) {
        self.compartilhado.travar().pausado = true;
    }

    /// Volta a codificar: o próximo quadro sai na hora, como quadro-chave, mesmo que a captura
    /// não entregue nada novo (tela parada): aí sai de novo o último quadro.
    pub fn retomar(&self) {
        let mut p = self.compartilhado.travar();
        p.pausado = false;
        p.chave = true;
        p.repetir = true;
        drop(p);
        self.compartilhado.cv.notify_one();
    }

    /// Novo alvo de taxa (seleção adaptativa); vale a partir do próximo quadro.
    pub fn ajustar_bitrate(&self, bps: u32) {
        self.compartilhado.travar().bitrate = Some(bps);
    }

    /// Novo degrau do laço lento: lado menor até `altura_max` pixels (`0` = nativa) e até `fps`
    /// quadros por segundo (nunca acima do `ConfigEnvio::fps_max`). Vale no próximo quadro.
    pub fn ajustar_formato(&self, altura_max: u32, fps: f32) {
        self.compartilhado.travar().formato = Some((altura_max, fps));
    }

    pub fn estatisticas(&self) -> &EstatisticasEnvio {
        &self.estatisticas
    }
}

impl Drop for EnvioVideo {
    fn drop(&mut self) {
        self.compartilhado.travar().parar = true;
        self.compartilhado.cv.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Tamanho que vai ao encoder: o degrau do laço lento e, por cima, o viewport do celular.
fn tamanho_saida(
    largura: u32,
    altura: u32,
    altura_max: u32,
    viewport: Option<taildesk_proto::control::Viewport>,
) -> (u32, u32) {
    let (l, a) = escalar(largura, altura, altura_max);
    viewport.map_or((l, a), |v| v.fit(l, a))
}

fn laco(
    config: ConfigEnvio,
    mut encoder: Box<dyn VideoEncoder>,
    mut saida: Box<dyn SaidaDatagramas>,
    c: &Compartilhado,
    e: &EstatisticasEnvio,
) {
    let fps_config = config.fps_max.max(1.0);
    let mut fps = fps_config;
    let mut altura_max = 0u32;
    let mut intervalo = Duration::from_secs_f32(1.0 / fps);
    let mut reducao = Reducao::default();
    let mut ultimo_tamanho = (0u32, 0u32);
    let inicio = Instant::now();
    let mut proximo = inicio;
    let mut frag = Fragmentador::novo(config.stream_id);
    let mut imagem = Vec::new();
    // `imagem` tem o último quadro que saiu (para repetir ao retomar).
    let mut tem_imagem = false;
    let mut au = Vec::new();
    let mut chave = true;
    let mut bps = 0u32;
    loop {
        let (largura, altura, ordem) = {
            let mut p = c.travar();
            loop {
                if p.parar {
                    return;
                }
                let agora = Instant::now();
                let pronto = !p.pausado && (p.novo || (p.repetir && tem_imagem));
                if pronto && agora >= proximo {
                    break;
                }
                p = if pronto {
                    c.cv.wait_timeout(p, proximo - agora)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                } else {
                    c.cv.wait(p).unwrap_or_else(PoisonError::into_inner)
                };
            }
            if p.novo {
                std::mem::swap(&mut p.buf, &mut imagem);
                p.novo = false;
                tem_imagem = true;
            }
            p.repetir = false;
            chave |= std::mem::take(&mut p.chave);
            let formato = p.formato.take();
            if let Some((a, f)) = formato {
                altura_max = a;
                fps = f.clamp(1.0, fps_config);
                intervalo = Duration::from_secs_f32(1.0 / fps);
            }
            let nova_taxa = p.bitrate.take();
            if let Some(b) = nova_taxa {
                bps = b;
            }
            if nova_taxa.is_some() || (formato.is_some() && bps != 0) {
                // O encoder divide a taxa pelo FPS com que abriu: com menos quadros, cada um
                // ganha a parte dos que não saem.
                encoder.ajustar_bitrate(taxa_do_encoder(bps, fps, fps_config));
            }
            (p.largura, p.altura, p.ordem.unwrap_or(OrdemRgb::Bgrx))
        };
        let t = Instant::now();
        proximo = (proximo + intervalo).max(t);
        if !chave && saida.na_fila() > fila_maxima(bps) {
            e.pulados.fetch_add(1, Ordering::Relaxed);
            e.fila_cheia.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        e.captura.store(juntar(largura, altura), Ordering::Relaxed);
        let (l, a) = tamanho_saida(largura, altura, altura_max, config.viewport);
        let dados: &[u8] = if (l, a) == (largura, altura) {
            &imagem
        } else {
            reducao.reduzir(&imagem, (largura, altura), (l, a))
        };
        if (l, a) != ultimo_tamanho {
            // O encoder reabre no tamanho novo.
            chave = true;
            ultimo_tamanho = (l, a);
        }
        let q = QuadroRgb {
            largura: l,
            altura: a,
            stride: l as usize * 4,
            ordem,
            dados,
        };
        let tipo = match encoder.codificar(&q, chave, &mut au) {
            Ok(Some(tipo)) => tipo,
            Ok(None) => {
                e.pulados.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            Err(_) => {
                // O encoder pode ter avançado as referências sem o quadro sair: o próximo
                // tem de ser chave, ou o controlador decodifica em cima de um quadro que não
                // recebeu.
                e.erros.fetch_add(1, Ordering::Relaxed);
                chave = true;
                continue;
            }
        };
        e.encode_us
            .fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
        let Some(max) = saida.max_datagrama() else {
            e.erros.fetch_add(1, Ordering::Relaxed);
            chave = true;
            continue;
        };
        let e_chave = tipo == TipoQuadro::Chave;
        let pts = t.duration_since(inicio).as_micros() as u32;
        let mut n = 0u64;
        let ok = frag.fragmentar(&au, e_chave, pts, max, |d| {
            saida.enviar(d);
            n += 1;
        });
        if !ok {
            e.erros.fetch_add(1, Ordering::Relaxed);
            chave = true;
            continue;
        }
        chave = false;
        e.quadros.fetch_add(1, Ordering::Relaxed);
        e.tamanho.store(juntar(l, a), Ordering::Relaxed);
        e.chaves.fetch_add(u64::from(e_chave), Ordering::Relaxed);
        e.bytes.fetch_add(au.len() as u64, Ordering::Relaxed);
        e.datagramas.fetch_add(n, Ordering::Relaxed);
    }
}

/// Taxa para o encoder rodando a `fps` quando ele abriu para `fps_config`.
fn taxa_do_encoder(bps: u32, fps: f32, fps_config: f32) -> u32 {
    if fps >= fps_config {
        return bps;
    }
    (f64::from(bps) * f64::from(fps_config) / f64::from(fps.max(1.0))).min(f64::from(u32::MAX))
        as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menos_fps_da_mais_bits_por_quadro() {
        assert_eq!(taxa_do_encoder(4_000_000, 60.0, 60.0), 4_000_000);
        assert_eq!(taxa_do_encoder(4_000_000, 30.0, 60.0), 8_000_000);
        assert_eq!(taxa_do_encoder(4_000_000, 90.0, 60.0), 4_000_000);
        assert_eq!(taxa_do_encoder(u32::MAX, 1.0, 60.0), u32::MAX);
    }

    #[test]
    fn viewport_do_celular_limita_em_qualquer_degrau() {
        let celular = Some(taildesk_proto::control::Viewport {
            w_px: 2400,
            h_px: 1080,
            dpi: 420,
        });
        // Nativo: 4K vira o que cabe no celular.
        assert_eq!(tamanho_saida(3840, 2160, 0, celular), (1920, 1080));
        // Degrau do laço lento menor que o viewport: vale o degrau.
        assert_eq!(tamanho_saida(3840, 2160, 720, celular), (1280, 720));
        // Sem viewport (desktop), só o degrau.
        assert_eq!(tamanho_saida(3840, 2160, 0, None), (3840, 2160));
    }
}
