<p align="center">
  <img src="assets/nitroplay-logo.png" alt="NitroPlay" width="480">
</p>

<h1 align="center">NitroPlay</h1>

<p align="center">Cliente moderno de juego remoto en <strong>Rust puro</strong> para PS4 y PS5 (con soporte temático multiplataforma), en español, con 40 temas de juegos y 35 marcos visuales.</p>

<p align="center">
  <a href="COPYING"><img src="https://img.shields.io/github/license/pilahito/NitroPlay?label=licencia" alt="Licencia AGPL-3.0"></a>
  <img src="https://img.shields.io/badge/hecho_en-Rust_puro-orange" alt="Hecho en Rust puro">
  <img src="https://img.shields.io/badge/plataformas-Windows_x64_%7C_Android_(en_curso)-1D9DD0" alt="Windows x64 y Android">
  <a href="https://github.com/pilahito/NitroPlay/releases"><img src="https://img.shields.io/github/v/release/pilahito/NitroPlay?label=release" alt="Última release"></a>
</p>

---

## Reescrito en Rust desde cero

El cliente actual de Windows (`rust/`) está desarrollado íntegramente en **Rust puro** sin depender en tiempo de ejecución de `libchiaki`, Qt/QML ni OpenGL:

- **`nitroplay-core`:** núcleo nativo de descubrimiento LAN, encendido remoto (`WAKEUP`), registro PIN + criptografía (`rpcrypt`), canal de sesión cifrado `Ctrl` (`ConsoleBackend` / `NitroPlaySession`), gestor de packs `.zip`, buscador oficial de fondos HD y actualizador integrado con verificación SHA-256.
- **`nitroplay-gui`:** aplicación de escritorio en Windows (`wry` + `tao`) con login integrado de PlayStation Network (PSN), gestión de consolas, galerías visuales de temas/marcos y pestaña **Novedades** autoactualizable.
- **`psn-account` y `nitroplay-cli`:** autenticación OAuth/Account-ID de PSN y utilidades de línea de comandos.

*(El árbol histórico en C++ se conserva únicamente como referencia de protocolo; el desarrollo activo está en la rama [`rust-paso0-titan`](https://github.com/pilahito/NitroPlay/tree/rust-paso0-titan)).*

---

## Temas y marcos incluidos (40 temas · 35 marcos)

NitroPlay incluye una interfaz limpia y nítida (sin degradados borrosos) con **40 temas completos de juegos** organizados por plataforma y **35 marcos visuales PNG con centro transparente** integrados de fábrica:

- **PlayStation (12 temas · 12 con marco):** *PlayStation 5*, *God of War*, *Marvel's Spider-Man 2*, *Astro Bot*, *Ghost of Tsushima*, *The Last of Us*, *Horizon Forbidden West*, *Bloodborne*, *Uncharted 4*, *Ratchet & Clank*, *Death Stranding* y *Gran Turismo 7*.
- **Nintendo (10 temas · 10 con marco):** *Super Mario Odyssey*, *Tears of the Kingdom*, *Pokémon*, *Metroid Dread*, *Kirby y la tierra olvidada*, *Super Smash Bros. Ultimate*, *Breath of the Wild*, *Mario Kart 8 Deluxe*, *Splatoon 3* y *Xenoblade Chronicles 3*.
- **Retro / Clásicos (8 temas · 8 con marco):** *PS1 Clásico*, *Crash Bandicoot*, *Super Nintendo Retro*, *Final Fantasy VII*, *Metal Gear Solid*, *Silent Hill 2*, *Castlevania* y *Sonic the Hedgehog*.
- **Multiplataforma (10 temas · 5 con marco):** *Cyberpunk 2077*, *Elden Ring*, *Red Dead Redemption 2*, *Resident Evil 4*, *The Witcher 3* (con marco), y *Baldur's Gate 3*, *Grand Theft Auto V*, *Sekiro*, *Persona 5 Royal* y *Monster Hunter World* (paleta + fondo HD).

### Funciones de personalización
- **Arte oficial HD automático:** descarga automática en segundo plano desde la API oficial de Steam (`library_hero.jpg` / `page_bg_generated_v6b.jpg` / `header.jpg`) con respaldo automático de Wallhaven (`16:9`, mínimo `1920x1080`).
- **Marcos en ventana y pantalla completa:** vista previa en directo, atajo `F9` para mostrar/ocultar el marco, `F11` para pantalla completa y recorte automático a transparencia (`alpha = 0`) por *flood-fill* si importas marcos propios con el centro negro.
- **Importar y Exportar packs (`.zip`):** instala carpetas o `.zip` personalizados, busca fondos propios (Alpha Coders, PlayStation Oficial, GameWallpapers libres) y exporta todos tus marcos y fondos descargados en un `.zip`.

---

## Descarga e instalación en Windows

Puedes descargar directamente el ejecutable compilado para Windows desde **[Releases](https://github.com/pilahito/NitroPlay/releases/latest)** (`NitroPlay-windows-x64.exe` + `SHA256SUMS.txt`).

Las futuras actualizaciones aparecen directamente en la pestaña **Novedades** dentro de NitroPlay con descarga, verificación SHA-256 y botón **Actualizar y reiniciar**.

### Compilar desde el código fuente (Windows / Rust)

Requisitos: toolchain estable de Rust (`rustup`) y WebView2 (incluido en Windows 11/10).

```powershell
git clone -b rust-paso0-titan https://github.com/pilahito/NitroPlay.git
cd NitroPlay\rust
cargo test --workspace --exclude nitroplay-ref-sys
cargo run -p nitroplay-gui
```

---

## Primeros pasos

1. **Activa el Uso a distancia (Remote Play)** en tu PS4 o PS5 (Ajustes → Sistema → Uso a distancia). Si quieres encenderla desde reposo, habilita también el encendido desde la red.
2. **Inicia sesión en PSN** desde la pestaña **Cuenta PSN** dentro de la propia ventana para obtener tu `Account-ID`.
3. **Busca y vincula tu consola** en **Consola** usando el PIN de 8 dígitos generado en Ajustes → Uso a distancia → Vincular dispositivo.
4. **Despierta o conecta** con los botones **Despertar (WAKEUP)** (`620 Server Standby` → `200 Ok`) y **Conectar (Sesión)**.
5. **Personaliza NitroPlay** en **Temas**, **Marcos** y **HDR y calidad**.

---

## Estado del desarrollo

- **Listo en Rust:** cuenta PSN, descubrimiento LAN y `WAKEUP`, registro PIN, canal de sesión cifrado `Ctrl`, 40 temas con arte oficial HD, 35 marcos transparentes empaquetados, importador/exportador `.zip` y autoactualizador de GitHub (**Novedades**).
- **En progreso:** flujo completo UDP Takion/Senkusha hacia renderizador nativo `wgpu` (DX12 + HDR10 + marcos PNG en vivo), soporte completo de DualSense, juego fuera de casa y clientes Android / Meta Quest mediante `nitroplay-ffi`.

---

## Créditos y licencia

NitroPlay se publica bajo la licencia **[GNU Affero General Public License v3.0](COPYING)** (`AGPL-3.0`).

Proyecto comunitario independiente escrito en Rust con soporte de protocolo inspirado en la documentación comunitaria de Remote Play y en [chiaki-ng](https://github.com/chiaki-ng/chiaki-ng) / [Chiaki](https://git.sr.ht/~thestr4ng3r/chiaki). NitroPlay no está afiliado, patrocinado ni certificado por Sony Interactive Entertainment.
