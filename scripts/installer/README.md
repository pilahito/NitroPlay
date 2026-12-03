# Instalador opcional para Windows

Es para **instalar NitroPlay por primera vez**. Para una instalación existente, abre **Novedades**; no ejecutes este asistente ni muevas su ejecutable.

## Usar

1. Extrae el paquete completo en una carpeta temporal.
2. Abre Windows PowerShell en esa carpeta y ejecuta `.\Instalar-NitroPlay.ps1`. Usa un paquete de confianza de las [versiones oficiales](https://github.com/pilahito/NitroPlay/releases).
3. Elige la carpeta de instalación. Se instalará un solo `NitroPlay.exe` y se añadirá un acceso en Inicio, no en el Escritorio. No requiere permisos de administrador si la carpeta elegida permite escribir con tu cuenta.

El script verifica el SHA-256 antes de copiar y antes de colocar el ejecutable. El archivo de sumas aporta integridad, no firma el código. Los ajustes, los temas y los marcos siguen usando las ubicaciones normales de NitroPlay. El asistente no modifica Novedades.

## Crear un paquete opcional

Incluye estos tres archivos en la raíz de un ZIP independiente, por ejemplo `NitroPlay-instalador-primera-vez.zip`:

- `Instalar-NitroPlay.ps1`
- `NitroPlay-windows-x64.exe` (el binario de la versión)
- `SHA256SUMS.txt` (publicado con esa misma versión)

No sustituye al ejecutable de actualización en GitHub. Mantén como activos independientes `NitroPlay-windows-x64.exe` y `SHA256SUMS.txt` para el actualizador incorporado.

Opcionalmente, para una prueba o un despliegue no interactivo, usa `-Destination`, `-NoShortcut`, `-NoLaunch` o `-WhatIf`.
