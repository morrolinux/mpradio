# mpradio — piano di riscrittura (Rust + Buildroot)

Documento vivo: è il punto di ripartenza di ogni sessione di lavoro.
Aggiornare **Stato** e **Diario** a fine sessione.

## Obiettivi

1. Trasmettitore FM stereo + RDS su Raspberry Pi, **Pi 1 (ARM1176, 700 MHz) come target primario**,
   prestazioni pari o migliori di mpradio-py (PyAV + sox + PiFmAdv).
2. Sorgenti: chiavetta USB (mp3, m4a/aac, flac, ogg/vorbis, wav, alac) e Bluetooth A2DP (speaker).
3. Boot in pochi secondi; **nessuna corruzione** dopo uno stacco improvviso dell'alimentazione.
4. Configurabile (file sulla chiavetta, poi app companion Android).
5. Niente sound server (PulseAudio/PipeWire), niente sox, niente Python a runtime.

## Decisioni prese (e perché)

| Tema | Decisione | Motivo |
|---|---|---|
| Linguaggio | Rust, un solo binario `mpradio` statico (musl) | nessuna dipendenza di sistema, si copia su qualsiasi Pi per test |
| OS | Linux minimale con **Buildroot 2026.02.x LTS**, BusyBox init + mdev | boot veloce, rootfs controllata al 100% |
| Bare metal | **scartato** | nessuno stack BT classico/A2DP disponibile; costo enorme |
| Motore FM (Pi 1) | **PiFmAdv** come processo figlio (stdin WAV + FIFO `--ctl` per RDS) | unico motore che gira in tempo reale sul Pi 1 |
| Motore FM (Pi 2+) | opzionale: backend **txengine** (Rust, GPLv3, successore di PiFmAdv) | txengine non supporta ARMv6 (53% CPU su Pi 2 a 600 MHz) |
| A2DP | **sink nativo**: `MediaEndpoint1` registrato su BlueZ via D-Bus (`zbus`), fd del transport letto direttamente, **decoder SBC in Rust puro** | niente bluez-alsa/PipeWire; meno processi sul Pi 1; nessun C da cross-compilare |
| Decodifica file | `symphonia` (Rust puro) | sostituisce PyAV/ffmpeg; da verificare con `mpradio bench` sul Pi 1 |
| Formato interno | PCM s16 stereo 44.1 kHz, stream continuo verso il trasmettitore | PiFmAdv non va mai riavviato tra un brano e l'altro (niente buchi di portante) |
| Rootfs | squashfs read-only; `/data` ext4 piccola (journal) per stato e pairing BT | lo stacco corrente non può corrompere nulla di importante |
| Chiavetta USB | montata **ro**; rw solo durante upload (futuro), poi fsync + ro | idem |
| Stato persistente | file scritti in modo atomico (tmp + fsync + rename) su `/data` | idem |
| Licenza | GPLv3 (invariata) | compatibile con txengine e PiFmAdv |

### Perché A2DP nativo e non bluez-alsa (domanda del 9/12/2026)
bluez-alsa era proposto solo per avere audio "subito" riducendo il rischio. Non c'è un motivo tecnico
per passarci: l'endpoint A2DP è ~300 righe di D-Bus, e il decoder SBC è piccolo e testabile contro
`sbcenc`/`sbcdec` di riferimento. Quindi si va diretti all'implementazione nativa.

## Architettura

```
                 ┌──────────── mpradio (un processo) ─────────────┐
 USB stick ──▶ library/playlist ─▶ decoder (symphonia) ─┐          │
                                                        ├─▶ engine ─┼─▶ PiFmAdv (stdin WAV s16/44.1k)
 Telefono ─A2DP─▶ bluetoothd ─fd─▶ SBC decoder ─▶ ring ─┘   │      │     └─ FIFO --ctl ◀─ RDS (PS/RT scroll)
                                                            │      │
 FIFO /run/mpradio/ctl, GPIO, (BLE app) ───▶ comandi ───────┘      │
 /data/mpradio/state.json  ◀── persistenza atomica (posizione, coda)│
                 └─────────────────────────────────────────────────┘
```

- **engine**: un thread che sceglie la sorgente (BT attivo > USB > silenzio), applica guadagno e
  toni, scrive blocchi su `Output`. La scrittura bloccante sulla pipe di PiFmAdv dà il ritmo
  (back-pressure): nessun timer, nessun busy loop.
- **Bluetooth**: `bluetoothd` resta (stack kernel + BlueZ). mpradio registra agent (pairing senza
  PIN), endpoint SBC sink, rende l'adattatore visibile, legge i metadati AVRCP per l'RDS.
  Deriva di clock telefono/Pi compensata con il livello del ring buffer (un blocco suonato con qualche frame in
  più o in meno, interpolato). Il ritardo totale (~420 ms) è dichiarato al telefono, che ritarda il video.
- **Output** astratto: `pifmadv` (Pi), `wav` su stdout/file (sviluppo su PC: `| ffplay -`),
  in futuro `txengine`, `alsa` (jack analogico).

### Layout repository
```
Cargo.toml                 workspace
crates/sbc/                decoder SBC in Rust puro (+ test contro sbcenc/sbcdec)
crates/mpradio/            binario: config, decode, engine, output, rds, playlist, bt, control
buildroot-ext/             BR2_EXTERNAL: defconfig, board (config.txt, overlay, script), package/pifmadv
tools/Containerfile        ambiente di build (Debian trixie + rustup + dipendenze Buildroot)
tools/dev.sh               esegue comandi nel container
Makefile                   entry point: test, arm, image
legacy/                    vecchio codice C++/script (riferimento)
```

### Comandi
```sh
tools/dev.sh make test          # test su host (incluso SBC vs riferimento)
tools/dev.sh make arm           # binario statico ARMv6 in target/arm-unknown-linux-musleabihf/release/mpradio
tools/dev.sh make image         # immagine SD completa in .build/output/images/sdcard.img (lento la prima volta)
# su PC, senza Pi:
cargo run -- play song.mp3 --output wav:- | ffplay -
cargo run -- run --music-dir ~/Music --data-dir /tmp/mp --no-bt --output wav:- | ffplay -
# sul Pi (anche Raspbian esistente, binario statico):
mpradio bench song.mp3          # velocità di decodifica (x realtime)
```

## Milestone

Legenda: [x] fatto · [~] in corso/parziale · [ ] da fare

### M0 — Fondamenta
- [x] Branch `rust-rewrite`, codice vecchio in `legacy/`
- [x] Container di sviluppo + `tools/dev.sh`
- [x] Questo piano

### M1 — Immagine Buildroot (boot rapido, read-only)
- [x] BR2_EXTERNAL `buildroot-ext/`, defconfig `mpradio_armv6_defconfig` (Pi 1 A/B/B+, Zero, Zero W: kernel `bcmrpi`)
- [x] Firmware cut-down, `boot_delay=0`, `disable_splash=1`, `gpu_freq=250` (richiesto da PiFmAdv per PLLC), audio off
- [x] Kernel: squashfs/ext4/vfat/exfat built-in, BT come moduli (caricati da mdev via modalias)
- [x] Partizioni: boot (vfat) · rootfs (squashfs, ro) · data (ext4, 64 MB)
- [x] Init BusyBox: mount `/data` (journal), `/var/lib/bluetooth` → `/data/bluetooth`, avvio dbus, bluetoothd, mpradio
- [x] Pacchetto `pifmadv` (commit fissato, build per ARMv6, `RASPI=1`)
- [x] Il binario `mpradio` (musl statico) viene copiato nell'immagine dal post-build
- [ ] **Da verificare su hardware**: tempo di boot (obiettivo < 8 s alla portante), PiFmAdv su kernel moderno
      (canale DMA 14, mailbox `/dev/vcio`), `gpu_mem` sufficiente con firmware cut-down
- [x] Kernel ridotto (fragment: no ftrace/kprobes/kgdb, no fb/VT, LZ4, no crypto self-test, ...) — BT intatto
- [x] mpradio avviato presto (S02, prima di mdev/dbus/BT/rete); config della chiavetta in cache su /data
- [x] Misurato sul Pi 1 reale: **~5 s dall'alimentazione alla musica** (prima ~13 s)
- [ ] Defconfig `mpradio_armv7_defconfig` (Pi 2/3/Zero 2 W)

### M2 — Player Rust (USB → FM)
- [x] Config INI compatibile con `pirateradio.config` (default < chiavetta < `/data/mpradio/mpradio.conf` < `--config`)
- [x] Decodifica symphonia → s16 stereo 44.1 kHz (resampler cubico solo se serve)
- [x] DSP: guadagno, treble (shelving biquad)
- [x] Output PiFmAdv (header WAV streaming, FIFO ctl) + output WAV per PC
- [x] RDS: PS, RT con pattern `$ARTIST_NAME - $SONG_NAME` e scorrimento (`charsJump`, `updateInterval`)
- [x] Libreria/playlist: scansione chiavetta, shuffle, "persistent playlist" (niente ripetizioni finché non finisce)
- [x] Ripresa dalla posizione (hh:mm:ss) dopo riavvio, stato atomico su `/data`
- [x] Montaggio automatico chiavetta (ro) e attesa hot-plug
- [x] FIFO di controllo `/run/mpradio/ctl`: `next|previous|pause|resume|poweroff|reboot|rescan`
- [x] `mpradio bench <file>`
- [x] CPU sul Pi 1 misurata: 71% totale dopo la patch a PiFmAdv (era 99%)
- [x] Confermato a orecchio sul Pi 1: niente più stuttering
- [ ] Se symphonia risultasse lento su ARMv6: profilare (perf), valutare decoder mp3 alternativo

### M3 — Bluetooth A2DP sink nativo
- [x] Crate `sbc`: decoder SBC (mono/dual/stereo/joint, 4/8 subband, loudness/SNR), test vs `sbcdec`
- [x] Adapter: power, alias, discoverable/pairable permanenti
- [x] Agent `NoInputNoOutput` (pairing automatico)
- [x] `MediaEndpoint1` SBC sink, `SetConfiguration`, `Acquire` del transport, lettura RTP → SBC → PCM
- [x] Ring buffer con compensazione deriva, priorità BT sulla chiavetta (pausa/ripresa automatica)
- [x] Metadati AVRCP (`MediaPlayer1.Track`) → RDS; `next/previous` inoltrati al telefono quando in BT
- [x] Verificato con un telefono reale sul Pi 1 (2026-12-10)
- [ ] Volume assoluto AVRCP (`MediaTransport1.Volume`) → guadagno
- [ ] Codec AAC (symphonia ha AAC-LC) — opzionale, migliore qualità con iPhone
- [ ] Pi Zero W: UART BT (`btattach` + firmware BCM43430)

### M4 — Hardware e affidabilità
- [x] Pulsante GPIO (char device, `[REMOTE] buttonGpio`, default BCM 3): click = next, doppio click =
      pausa, 1 s = poweroff; si arma solo dopo 1 s rilasciato (un pin sbagliato non spegne la radio)
- [x] Pulsante reale verificato sul Pi 1 (2026-12-10)
- [ ] LED di stato
- [ ] Watchdog hardware (`bcm2835_wdt`) + riavvio di PiFmAdv se muore
- [x] Test di stacco alimentazione in QEMU (`tools/powercut/`): tagli casuali ripetuti + replay di ogni
      possibile punto di taglio dal log delle scritture su SD (`blklogwrites`)
- [x] `/data` si ripara da sola (`e2fsck` in `S01data`) se un taglio strappa il superblock ext4
- [ ] Stacco alimentazione ripetuto sul Pi reale (relè o presa smart): copre anche il controller della SD
- [ ] Output analogico (jack 3.5) via ALSA

### M5 — Companion app / controllo remoto
- [x] Server BLE GATT (via BlueZ `GattManager1`) + advertising LE: impostazioni, next/prev/pausa, stato
      con notifiche (`ble.rs`); impostazioni in `/data/mpradio/mpradio.conf`, applicate a caldo (`reload`)
- [x] App: pagina Web Bluetooth installabile (PWA, offline) in `remote/`, pubblicata su GitHub Pages
      (branch `gh-pages`) — niente toolchain Android; verificata con un Pixel 8 sul Pi 1 (2026-12-12)
- [x] Coda (schermata iniziale: riordino, rimozione, mescola), ricerca brani e playlist nell'app; impostazioni
      nel menu ☰ (`library.rs`, caratteristica `...7004`). Provato solo su PC con un finto BlueZ
- [ ] Coda/ricerca/playlist: verifica su Pi 1 + telefono (cache GATT del telefono abbinato, velocità, CPU)
- [ ] Ricezione file: OPP (obexd, "Condividi → Bluetooth") e/o Wi-Fi on-demand + HTTP (Pi Zero W)
- [ ] (Opzionale) App Android nativa (Kotlin, BLE) se la PWA non basta — riferimento storico:
      github.com/morrolinux/mpradio-remote (RFCOMM)

### M7 — Aggiornamenti OTA
- [x] Livello 1: solo `mpradio`, in `/data/mpradio/bin` (`updater.rs`, `crates/update`, `mpradio-supervise`):
      firma Ed25519, prova di un minuto, rollback automatico; da chiavetta, rete (GitHub Releases) e ssh
- [x] Prova sul Pi 1: flash della 2.1.0, poi 2.2.0 (coda/ricerca/playlist) via Bluetooth dal telefono (2026-12-12)
- [x] Invio dall'app via BLE (caratteristica `...7005`, `Upload` in `updater.rs`): pezzi senza risposta con offset,
      ripresa dopo una disconnessione. Sul Pi 1: 1,9 MB in ~150 s (~13 KB/s), con varie disconnessioni riprese da sole
- [ ] Livello 2 (sistema intero, A/B): spazio già riservato (p2 da 64 MB, p4 vuota da 64 MB); da verificare
      `tryboot` sul Pi 1; kernel doppio nella partizione di boot

### M6 — Motore FM nativo (opzionale, lungo termine)
- [ ] Port in Rust del modulatore BCM2835 (DMA + PLLC/clock divider + MPX/RDS) ottimizzato per ARMv6,
      prendendo spunto da txengine (stessa licenza): elimina PiFmAdv e la pipe
- [ ] Backend `txengine` per Pi 2–5

## Rischi / domande aperte
- **Dongle Bluetooth del Pi 1**: quale modello? (Realtek → firmware `rtl_bt`, già incluso; CSR/Broadcom: nessun firmware)
- PiFmAdv è archiviato (ott. 2026): lo fissiamo a un commit e lo patchiamo noi se serve.
- Canale DMA 14 di PiFmAdv: nel kernel moderno appartiene al pool Linux (mask 0x7f35) ma di norma è libero.
- Il firmware cut-down (`start_cd.elf`, 16 MB GPU) potrebbe non bastare alla mailbox di PiFmAdv → in tal caso firmware standard + `gpu_mem=32`.
- symphonia su ARMv6 senza NEON: misurare con `mpradio bench` prima di ottimizzare.

## Stato
**Sessione 1 (2026-12-09)** — M0–M3 implementate, verificate **solo su PC**:
- 33 test (`make test`): decoder SBC identico a libsbc (SNR ~78 dB su 6 configurazioni), resampler,
  DSP, RDS, playlist, persistenza atomica, parsing RTP/A2DP, config legacy.
- Player end-to-end su PC: libreria → decodifica (mp3/m4a/flac/ogg, 44.1/48/22 kHz, mono/stereo) → WAV;
  `ctl next`, salvataggio su SIGTERM e ripresa della posizione verificati; file corrotti saltati.
- Lo stream WAV è accettato dal generatore MPX di PiFmAdv compilato su PC (harness in
  `.build/pifmadv-host/mpx_test.c`, non versionato): multiplex stereo con pilota a 19 kHz.
- Binario ARMv6 statico (3.3 MB, `Tag_CPU_arch: v6`, VFPv2) gira in `qemu-arm -cpu arm1176` con uscita
  bit-identica a x86.
- Bluetooth: compila e i pezzi puri sono testati; **mai provato con BlueZ reale né con un telefono**.
- Buildroot: immagine `sdcard.img` (131 MB) costruita; **avviata in QEMU** (`raspi1ap`) fino a userspace in
  ~5 s emulati: `/data` montata col journal, dbus/bluetoothd/dropbear partiti, `mpradio` avviato da init.
  In QEMU servono `initcall_blacklist=bcm2835_power_driver_init` (blocco non emulato) e
  `MPRADIO_PIFMADV=/bin/true` (il DMA di PiFmAdv corrompe la memoria dell'emulatore): limiti di QEMU,
  non del Pi reale.

**Prossima sessione (serve l'hardware):**
1. Flashare `.build/output/images/sdcard.img` sul Pi 1 (console seriale 115200 su GPIO14/15, oppure ssh
   `root`/`mpradio` via Ethernet).
2. `mpradio bench` su mp3 reali → CPU; poi `top` durante la trasmissione (mpradio + pi_fm_adv).
3. Verificare la portante con una radio; RDS; tempi di boot (`dmesg`, cronometro fino alla portante).
4. Pairing BT con il telefono (log: `MPRADIO_LOG=debug`), streaming, metadati, next/prev.
5. Staccare la corrente durante la riproduzione, più volte: deve ripartire dalla posizione.

## Diario
- 2026-12-09 — Ricerca: PiFmAdv archiviato, sostituito da txengine (Rust) che però esclude ARMv6 → PiFmAdv
  resta il motore per il Pi 1. Decisi Buildroot + Rust + A2DP nativo.
- 2026-12-10 — Prima build Buildroot completa (~1h20 la prima volta). Il boot in QEMU ha scoperto due bug
  dell'immagine, corretti: moduli kernel compressi xz che il kmod dell'immagine non sa caricare (→ moduli
  non compressi) e `bluetoothd` che esce se il modulo `bluetooth` non è caricato (→ caricato all'avvio da
  `/etc/modules-load.d`). Chiavi SSH e seed RNG ora persistono su `/data`.
  Il kernel `bcmrpi` compila migliaia di moduli inutili: ridurlo (M1) accorcerà build e boot.
- 2026-12-10 — **Primo boot su Pi 1 reale: OK, suona.** Problemi segnalati: pulsante (non ancora
  implementato → fatto, configurabile) e **stuttering**. Per lo stuttering, senza dati, solo mitigazioni
  sicure: pipe verso PiFmAdv 16→64 KB (~370 ms), PiFmAdv a nice -10, e diagnostica: ogni 30 s una riga
  `load:` nel log (`/run/mpradio/mpradio.log`) con CPU di sistema, mpradio, pi_fm_adv e % di tempo in
  attesa del trasmettitore (≈0% = mpradio non tiene il passo). Sospetto principale: CPU satura sul Pi 1,
  perché PiFmAdv da feb. 2022 ricampiona con soxr a 228 kHz in double; mpradio-py potrebbe aver usato
  una versione precedente. Servono i numeri dal Pi per decidere.
- 2026-12-10 — **Misurato sul Pi 1 (via ssh): CPU al 99%**, pi_fm_adv 85%, mpradio 14% (mpradio in
  attesa del trasmettitore 33% = non è lui il collo di bottiglia). Causa: il FIR passa-basso 15 kHz di
  PiFmAdv gira in double su ogni campione a 228 kHz. Patch `package/pifmadv/0001-...`: FIR spostato sui
  campioni d'ingresso (44.1 kHz) prima del resampler → 5x meno operazioni e filtro molto più ripido
  (-116 dB a 19 kHz invece di -15 dB). Trovato bug upstream: tap centrale calcolato in aritmetica intera
  (= 0, -1.2 dB); livello mantenuto identico all'originale (deviazione invariata, verificato ±0.05 dB).
  Risultato sul Pi: **sistema 99% → 71%, pi_fm_adv 85% → 58%**. Harness di prova (solo MPX, niente
  hardware): `.build/pifmadv-host/mpx_test.c`, non versionato.
- 2026-12-10 — Boot: misurato in QEMU con initcall_debug. `init_kprobe_trace` da solo 5.4 s; init scripts
  prima di mpradio ~13 s. Dopo kernel ridotto + mpradio in S02 + config in cache: init 3.8→1.4 s,
  mpradio 16.7→3.8 s, trasmettitore 19.9→4.1 s (QEMU, dall'avvio kernel). Pi reale prima: ~13 s
  all'audio. Aggiunti firmware BT Intel/MediaTek/Atheros/Qualcomm e tutte le varianti hci_uart.
  Nota: la build del kernel ha avuto segfault casuali di GCC con -j9: risolto con `BR2_JLEVEL=4`.
- 2026-12-10 — Confermato sul Pi 1 reale: boot in **5 s netti** dall'alimentazione alla musica (era ~13 s).
  Pulsante e Bluetooth confermati funzionanti dall'utente.
- 2026-12-10 — Test di stacco corrente in QEMU (`tools/powercut/`). 84 tagli casuali (boot, riproduzione,
  spam di `next`): `/data` sempre rw, nessun danno ext4, file di stato mai corrotti, playlist integra,
  ripresa mai più indietro dell'ultimo salvataggio. Replay di ogni punto di taglio (7733 stati da
  `blklogwrites`): file mpradio sempre vecchi-completi o nuovi-completi. **Bug trovato**: un taglio tra i
  due settori del superblock ext4 (scritto fuori dal journal) lo invalida → il kernel non monta `/data` →
  tmpfs per sempre (niente ripresa né pairing BT). Fix: e2fsprogs nell'immagine, `S01data` esegue
  `e2fsck -y` solo se il mount fallisce (~2.7 s in QEMU), ultima risorsa `mke2fs`. Verificato sugli stati
  strappati: si ripara e riprende la riproduzione. In QEMU serve anche `dwc_otg.fiq_enable=0
  dwc_otg.fiq_fsm_enable=0` per la chiavetta USB emulata.
- 2026-12-12 — **Telecomando BLE** (M5). Lezioni da BlueZ 5.79 + Android: (1) gli handle GATT seguono
  l'ordine di `GetManagedObjects` e il `fdo::ObjectManager` di zbus lo dà in ordine di hash → handle
  diversi a ogni avvio, cache GATT del telefono abbinato non più valida: handle fissi (0x0080…) e
  `GetManagedObjects` nostro, ordinato; (2) BlueZ mette il CCC nel primo slot libero del servizio: con
  le caratteristiche fuori ordine finiva sovrascritto → "GATT Error: Not supported" su `startNotifications`;
  (3) in Web Bluetooth anche `readValue()` emette `characteristicvaluechanged`: rileggere dal gestore
  crea un loop che satura la coda GATT di Android → ogni operazione GATT passa da una coda. Debug utile
  sul Pi: `kill -USR2 $(pidof bluetoothd)` attiva/disattiva i log di debug in `/var/log/messages`.
- 2026-12-12 — **OTA livello 1.** Lo script supervisore sta nella root in sola lettura, quindi deve funzionare
  con ogni aggiornamento futuro: conta gli avvii prima di lanciare il nuovo binario e torna indietro dopo 3
  senza conferma. Il `wget` di BusyBox non aveva HTTPS (ora sì, senza verifica dei certificati: basta la firma).
  Provato in QEMU con l'immagine vera: aggiornamento rotto → rollback, aggiornamento buono → confermato, 4
  stacchi di corrente durante installazione e prova, HTTPS verso GitHub col BusyBox ARM.
- 2026-12-12 — **Coda, ricerca e playlist nell'app.** Caratteristica `tracks` (handle 0x008b, in coda: gli altri
  handle non cambiano): richiesta JSON in scrittura, risposta in lettura, a pagine da 512 byte (limite GATT).
  La ricerca gira sulla radio, su nomi di file e cartelle (leggere i tag di tutta la chiavetta costerebbe
  troppo sul Pi 1). In coda i brani scelti dall'utente (`pinned`) precedono il resto della libreria. Lezione:
  togliere dal DOM la riga trascinata le fa perdere la pointer capture → si spostano le righe vicine.
- 2026-12-12 — **Primo OTA reale** (2.1.0 → 2.2.0, telefono → Pi 1 via BLE): riuscito. L'app però restava ferma su
  "restarting": `gatt.connect()` può non concludersi mai → timeout su ogni operazione GATT e connessione.
  Da capire: perché la connessione cade più volte durante l'invio.
- 2026-12-12 — **Titoli via Bluetooth.** Sul Pi 1 col Pixel 8 nessun titolo: BlueZ non creava il `MediaPlayer1`.
  Un telefono accoppiato dall'app si accoppia via LE, e BlueZ non ne legge mai i record SDP (né lo fa a richiesta:
  la connessione LE segna già i servizi come risolti); senza il record AVRCP, niente player. Ora li legge mpradio
  (`bt/sdp.rs`), li scrive nella cache di BlueZ e riconnette solo AVRCP: verificato sul Pi 1. Inoltre: il titolo
  veniva azzerato dalla disconnessione di *qualsiasi* dispositivo (anche il link LE dell'app), e ora viene anche
  riletto ogni 3 s. App: la ricerca è un pulsante (lente, in basso a sinistra) che apre un campo sopra la coda, non più una scheda.
  Pausa (app, pulsante, `ctl`): mentre suona il telefono va al telefono, poi riparte la chiavetta (voluto: in auto si
  ascolta la chiavetta e il telefono interviene solo per gli avvisi del navigatore). Provata con test automatici; la 2.2.1 è installata sul Pi 1 (via ssh) e confermata funzionante dall'utente.
  L'app si ricollega da sola se perde la radio, e all'apertura se il browser ha `getDevices()` (in Chrome serve il flag
  `enable-experimental-web-platform-features`, vedi README): all'apertura confermato dall'utente sul Pixel 8.
  Trovati e non corretti (stanno nell'immagine): `S02mpradio stop` non ferma un mpradio installato via OTA (il
  processo si chiama `current`); `bluetoothd` è crollato una volta alla chiusura di mpradio e nessuno lo riavvia.
- 2026-12-12 — **Bluetooth: latenza e micro-stutter.** Il ritardo era ~850-1200 ms: ring 200-500 ms +
  pipe sempre piena 370 ms + DMA di PiFmAdv 281 ms; mpradio-py scriveva al ritmo del telefono, quindi con la pipe
  quasi vuota. Inoltre la deriva dei clock non era davvero compensata: il ring si svuotava (silenzio di 200 ms) o
  si riempiva (taglio di 300 ms). Ora: pipe a ~60 ms con Bluetooth, ring + pipe regolati a 120 ms, i pacchetti in
  ritardo si aspettano consumando fino a 150 ms del DMA prima di suonare silenzio, e il ritardo è dichiarato al
  telefono (AVDTP delay reporting). Simulato su PC (pipe vera, finto PiFmAdv, stalli radio di 100-210 ms): da
  ~890 a ~405 ms, da 40-60 ms di silenzio a zero. Nel log, ogni 30 s, una riga `bluetooth: buffered ...` con
  buchi, pacchetti persi e attesa massima.
  Provato sul Pi 1 col Pixel 8: 4 minuti senza buchi né pacchetti persi, attesa massima 75 ms, 112-122 ms nel buffer,
  ritardo di 420 ms accettato; l'utente conferma il miglioramento. Trovato e non corretto: se mpradio riparte mentre il
  telefono resta collegato, il dongle (CSR 4.0) rifiuta l'annuncio BLE ("Invalid Parameters") e il telecomando non
  funziona finché il telefono non si scollega (poi si riprende da solo in meno di un secondo).
