# mdnav

Workspace de terminal para el día a día del desarrollador: explorá y editá tu repo, probá APIs, consultá bases de datos y manejá git, todo en una sola TUI.

- **Explorar y editar**: árbol de cualquier directorio con crear, renombrar, mover, copiar y borrar; búsqueda de archivos y `grep`; bookmarks y recientes; edición con tu editor favorito.
- **Preview**: código de cualquier lenguaje con syntax highlighting, Markdown renderizado con índice, links y diagramas Mermaid.
- **Studio HTTP** (`:@http`): cliente de APIs con collections [OpenCollection](https://www.opencollection.com/) versionables en git, environments, secretos en `.env`.
- **Studio SQL** (`:@sql`): conexiones y queries guardadas para SQLite, PostgreSQL y MySQL, con resultados paginados, TLS y explorador de tablas y columnas.
- **Studio KeePass** (`:@kp`): abre una base `.kdbx` en solo lectura, con búsqueda y copia de claves al portapapeles con borrado automático.
- **Git**: estado en el árbol y status, diff, commit, push, branches y stash desde la paleta.
- **Compartir** (`mdnav share`): links efímeros para logs, JSON, CSV, diffs o texto.

## Instalacion

**Windows (PowerShell):**
```powershell
irm https://raw.githubusercontent.com/csr91/mdnav/master/install.ps1 | iex
```

**Linux:**
```bash
curl -fsSL https://raw.githubusercontent.com/csr91/mdnav/master/install.sh | bash
```

El instalador pregunta si configurar el shell hook para cd automático con `Shift+G`.

## Desinstalacion

**Windows:**
```powershell
irm https://raw.githubusercontent.com/csr91/mdnav/master/uninstall.ps1 | iex
```

**Linux:** eliminá `~/.local/bin/mdnav` y la línea del hook en `~/.bashrc` o `~/.zshrc`.

## Uso

```bash
mdnav                # abre el directorio actual
mdnav ruta/proyecto  # abre una carpeta específica
mdnav --version      # versión instalada
```

## Compartir contenido (`mdnav share`)

Genera un link web efímero (un solo acceso) para cualquier contenido, sin abrir el explorador:

```bash
mdnav share --file error.log        # comparte un archivo, detecta el tipo por extension (.log, .csv, .json, .diff/.patch, o texto)
mdnav share --stdin < salida.txt    # comparte lo que llega por stdin
mdnav share --clipboard             # comparte el texto del portapapeles
```

Opciones: `--title <texto>`, `--ttl <segundos>` (por defecto 3600), `--open` (abre el link en el navegador). El comando copia el link al portapapeles e imprime la URL por stdout.

## Controles

### Navegación

| Tecla | Acción |
|-------|--------|
| `j` / `k` o `↑` / `↓` | mover selección en el árbol |
| `l` / `Enter` o `→` | expandir carpeta o abrir archivo |
| `h` / `Backspace` o `←` | colapsar carpeta o subir al padre |
| `← ←` (dos veces) | subir un nivel por encima del root |
| `Tab` / `Shift+Tab` | cambiar foco entre árbol y preview |
| `Shift+G` | cd pendiente al directorio del item |
| `Shift+E` | abrir archivo en el editor configurado |
| `Shift+R` | renombrar archivo o carpeta |
| `Shift+X` | eliminar con confirmación |
| `Shift+B` | marcar/desmarcar bookmark |
| `Shift+0` | pantalla completa del panel enfocado |
| `!` `@` `#` `$` `%` | proporción entre paneles, del 1 al 5 |
| `Ctrl+Shift+C` | copiar ruta del archivo seleccionado |
| `:q` | salir |

### Preview

| Tecla | Acción |
|-------|--------|
| `j` / `k`, `↑` / `↓` o `,` / `.` | scroll línea a línea |
| `PgUp` / `PgDn` | scroll rápido |
| `h` / `l` o `[` / `]` | navegar links |
| `Shift+T` | tabla de contenidos |
| `Shift+M` | acciones Mermaid |

El preview muestra la ruta del archivo actual en el titulo y metadata breve en la barra inferior. Un archivo que no es texto (PDF, planilla, imagen...) no se vuelca en pantalla: `Enter` una vez muestra qué es y otra vez lo abre con el programa del sistema.

### Selección y copia

| Tecla | Acción |
|-------|--------|
| `Shift+Y` | activar cursor de selección |
| `y` | marcar ancla (inicio de selección) |
| mover cursor | extiende el highlight |
| `y` | copiar al portapapeles y soltar ancla |
| `Esc` | salir del modo selección |

### Command palette (estilo vim)

Presioná `:` para abrir y escribí el comando. La paleta chica prioriza tus comandos recientes y muestra sugerencias por prefijo mientras tipeás; tambien entiende algunas intenciones (`buscar`, `copiar`, `indice`, `recientes`). Usá `:@commands` para abrir el catálogo grande agrupado por secciones, con todos los comandos y su descripción.

`:q` `:files` `:find` `:grep` `:marks` `:recent` `:create` `:git` `:@http` `:@sql` `:@kp` `:@jsonviewer` `:select` `:edit` `:rename` `:move` `:copy` `:delete` `:copypath` `:goto` `:toc` `:mermaid` `:fullscreen` `:bookmark` `:bookmarks` `:gitinfo` `:split1..5` `:sort` `:treeinfo` `:undo` `:@commands`

`:recent` abre los ultimos archivos visitados. `:marks` abre un popup filtrable con los bookmarks guardados. `:find` mantiene resaltada la ultima busqueda en el preview hasta abrir otro archivo o limpiar la busqueda. `:grep` busca texto en los archivos visibles del arbol y salta al resultado elegido.

`:move` y `:copy` abren un selector navegable de carpetas. Las operaciones no sobrescriben destinos existentes y la copia de carpetas se revierte si ocurre un error.

La barra inferior muestra siempre el modo activo (`TREE`, `PREVIEW`, `COMMAND`, `VISUAL`, `GREP`, etc.) para que sea mas claro donde estas parado. Cuando hay un archivo abierto tambien muestra posicion del preview (`line X/Y`, porcentaje), cantidad de lineas, tamanio y estado Git si corresponde.

`:treeinfo` alterna la informacion mostrada a la derecha de cada archivo en el arbol: tamanio, lineas u oculto.

`:sort` alterna el orden del arbol: nombre, fecha de modificacion o tamanio.

## Requests HTTP

mdnav envía requests HTTP guardados como archivos [OpenCollection](https://www.opencollection.com/) YAML, el formato abierto que Bruno usa de forma nativa. Una collection es una carpeta más del repo: se versiona con git y la misma carpeta se abre en Bruno.

```
api/
├── opencollection.yml     # config de la collection (auth, headers y variables heredables)
├── .env                   # secretos, ignorado por git
├── .env.sample            # nombres de los secretos, sin valores
├── environments/
│   ├── local.yml
│   └── prod.yml
└── users/
    ├── folder.yml         # defaults del folder
    └── get-user.yml       # un request por archivo
```

`:@http` abre el estudio esté donde esté el directorio de trabajo. Las collections viven en `~/.config/mdnav/collections` (o en `http_collections_dir` del config). La primera vez aparece `ejemplo`, un GET contra `https://httpbin.org/get`: `S` funciona sin elegir carpeta ni environment. `c` crea otra collection ahí, `/` filtra el árbol, `n` agrega un request.

El panel izquierdo es el árbol de collections (carpetas y requests; ★ es el abierto). A la derecha está el editor y abajo la response. En 80×24 se apilan. El borde grueso y el `●` marcan el panel con foco, y el pie cambia con ese panel. El editor muestra la URL escrita y, debajo en gris, la URL resuelta. Params y Headers son tablas de clave, valor y on/off.

| Tecla | Acción |
|-------|--------|
| `j` / `k` | moverse. Si hay cambios sin guardar, pregunta antes |
| `Tab` / `Shift+Tab` | árbol → editor → response |
| `h` / `l` | en el árbol, entrar o volver; en la tabla, cambiar de columna |
| `[` / `]` | pestañas del editor o de la response |
| `m` | cambiar el método (si no estás escribiendo un campo) |
| letra | si el campo está enfocado, entra en edición y escribe |
| `Enter` | editar el campo; `Esc` lo deja y guarda |
| `+` / `-` | agregar o quitar una fila |
| `n` | request nuevo |
| `c` / `C` | collection vacía / collection con el GET de ejemplo |
| `/` | buscar en el árbol |
| `r` | renombrar (el nombre no puede llevar `.` ni `/`) |
| `y` | duplicar (el archivo no lleva espacios; en la response, copiar el body) |
| `x` | borrar, con confirmación |
| `Shift+S` | enviar |
| `e` | editor de environments (`:@http env` también) |
| `Shift+E` | abrir el YAML en el editor |
| `Esc` `Esc` | salir del estudio; la response queda para la próxima vez |

El environment activo se guarda con la ruta canónica de la collection, así `mdnav .` y `mdnav /ruta` usan la misma clave.

Salir de un campo con `Esc` o `Enter`, y enviar con `Shift+S`, escriben el `.yml` OpenCollection. El título muestra `guardado` un momento. Si cambiás de panel, te movés en el árbol o salís del estudio con cambios sin guardar, pregunta `g` guardar, `d` descartar o `Esc` cancelar. No hay un guardado automático por tiempo. Si el disco falla, avisa y no tira lo que escribiste. `n`, `r`, `y` y `x` crean, renombran, copian y borran, tanto un request como la collection bajo el cursor.

Los requests salen en un thread aparte: la UI no se congela y `Esc` en la response abandona el que está en curso.

**Variables:** `{{nombre}}` se resuelve con esta precedencia: variables de la collection < environment < folders. `{{process.env.NOMBRE}}` lee el `.env` de la collection y después el entorno del proceso. Las variables `secret: true` de un environment no guardan valor en el archivo: mdnav las busca por nombre en `.env`. `e` edita esos environments (crear, renombrar, duplicar, borrar, y las variables) sin tocar el YAML a mano. Un secreto se escribe en `.env` y en pantalla se ve enmascarado.

**Auth:** en la pestaña Auth, `none`, `inherit`, `bearer`, `basic` y `apikey` (header o query). `inherit` toma la del folder más cercano o la de la collection. Los perfiles con nombre vienen después; `a` queda reservada para eso.

**Fuera de alcance por ahora:** perfiles de auth con nombre, pegar un curl, importar Postman desde el estudio, scripts y assertions (se avisa cuántos tiene el request), bodies multipart, file y GraphQL nativo, y auth OAuth, AWS, digest y NTLM.

Con **Solo Mds** activado, el árbol igual muestra los `.yml` de las collections y los exports de Postman.

## Studio SQL

`:@sql` abre el estudio de bases de datos, esté donde esté el directorio de trabajo. Hay tres motores: **SQLite** (vía `rusqlite`), **PostgreSQL** (vía `postgres`) y **MySQL** (vía `mysql`). El motor se elige al crear la conexión y lo comparten todos sus entornos; queda guardado como `engine` en `connection.toml`. Las conexiones viven en `~/.config/mdnav/sql` (o en `sql_connections_dir` del config), una carpeta por conexión:

```
sql/
└── ejemplo/
    ├── connection.toml    # motor y entornos de la conexión
    ├── .env               # valores de los entornos secretos
    ├── ejemplo.sqlite     # la base de ejemplo
    └── listar-notas.sql   # una query por archivo
```

La primera vez aparece `ejemplo`, una conexión SQLite con una tabla `notas` y la query `listar-notas`. `c` abre el formulario de conexión nueva y `e` el de una existente. `n` agrega una query.

**Formulario de conexión.** `c` (conexión nueva), `Shift+E` (entorno nuevo en la conexión del cursor) y `e` (editar) abren el mismo formulario, con un campo por dato en vez de un connection string escrito a mano:

| Campo | Qué es |
|-------|--------|
| Nombre / Entorno | nombre de la conexión, o del entorno si es uno nuevo |
| Motor | `postgres`, `mysql` o `sqlite`; solo se elige al crear la conexión |
| Host, Puerto, Usuario, Clave, Base | los datos del servidor. El puerto arranca en el default del motor (5432 o 3306) y la clave se ve como `•••` |
| TLS | solo PostgreSQL: `auto`, `obligatorio` o `desactivado` (el `sslmode` del connection string) |
| Certificado | `validar` o `no validar`, para un servidor con certificado autofirmado o de una CA interna |
| Secreto | si el valor va al `.env` de la conexión (por defecto sí) o queda en `connection.toml` |
| Archivo | con SQLite, la ruta del `.sqlite` en vez de todo lo anterior. `~/` se expande |

| Tecla | Acción |
|-------|--------|
| `Tab` / `Shift+Tab` o `↓` / `↑` | campo siguiente / anterior |
| `←` / `→` o `Espacio` | cambiar el valor de Motor, TLS, Certificado y Secreto |
| `Ctrl+T` o `F5` | probar la conexión sin guardar: muestra la versión del servidor o el error. Espera hasta 8 segundos |
| `Ctrl+R` | mostrar u ocultar la clave |
| `Enter` | guardar |
| `Esc` | cancelar |

Si ya tenés el connection string, pegalo entero en **Host**: al cambiar de campo, probar o guardar se reparte en los campos (y al crear una conexión, también elige el motor). Usuario, clave y base se escapan al guardar, así que una clave con `@`, `/` o `:` funciona sin tocarla.

`e` sobre un entorno edita ese entorno; sobre una conexión, el entorno activo. Guardar una edición descarta la lista de `Tablas` en memoria, que venía del valor anterior. Un valor que el formulario no sabe separar (por ejemplo un DSN de PostgreSQL `host=... user=...`) se edita como un solo campo de texto y no se reescribe.

Lo que queda guardado es lo mismo de siempre, un solo valor por entorno, que depende del motor:

| Motor | Se escribe como | Valor del entorno |
|-------|-----------------|-------------------|
| SQLite | `sqlite` o `sqlite3` | ruta del archivo `.sqlite` |
| PostgreSQL | `postgres`, `postgresql` o `pg` | `postgres://usuario:clave@host:5432/base` |
| MySQL | `mysql`, `maria` o `mariadb` | `mysql://usuario:clave@host:3306/base` |

El panel izquierdo es el árbol de conexiones: cada conexión muestra su motor (`[sqlite]`, `[postgres]`, `[mysql]`) y despliega sus entornos (`env:`, con 🔒 si es secreto), la rama `Tablas` y sus queries. A la derecha está la query arriba y el resultado abajo. El borde marca el panel con foco y el pie cambia con ese panel.

Para ejecutar hace falta una conexión activa y un entorno. `Enter` sobre una conexión la despliega y la activa (`(activa)`), sobre un entorno lo elige (`(activo)`) y sobre una query la carga en el editor. Si la conexión tiene un solo entorno, se elige solo. El entorno activo se guarda en el config con la ruta canónica de la conexión.

| Tecla | Acción |
|-------|--------|
| `j` / `k` o `↑` / `↓` | moverse en el árbol; en el resultado, de fila |
| `h` / `l` o `←` / `→` | en el resultado, de columna; `Inicio` / `Fin` van a la primera y la última, `g` / `G` a la primera y la última fila |
| `Ctrl+C` | en la query, copiarla completa |
| `Ctrl+Z` | en la query, deshacer |
| `v` / `V`, `Shift+flechas` | en el resultado, seleccionar celdas / filas enteras; `Ctrl+A` toda la página, `Esc` suelta |
| `y` / `Y` | en el resultado, copiar la celda o la selección / lo mismo con los títulos |
| `Ctrl+T` / `Ctrl+W` | pestaña nueva / cerrar la actual |
| `F2` / `F3` | pestaña anterior / siguiente |
| `Shift+1..5` | en el árbol o el resultado, ancho de la columna izquierda |
| `Shift+0` | con el foco en el resultado, pantalla completa o volver |
| `Tab` / `Shift+Tab` | árbol → query → resultado (`Shift+Tab` al revés) |
| `Enter` | en el árbol, activar conexión, elegir entorno, abrir query o desplegar `Tablas` y una tabla; en la query, bajar de línea |
| `F5` | en la query o el resultado, ejecutar |
| `F4` | en la query, agrandar el editor a todo el alto o volver |
| letra | en la query, escribe; `Backspace` y `Supr` borran |
| `←` / `→` / `↑` / `↓`, `Inicio` / `Fin` | en la query, mover el cursor; `Ctrl+←` / `Ctrl+→` salta de a una palabra |
| `Tab` con sugerencias | en la query, completar con la elegida (`↑` / `↓` eligen, `Esc` cierra la lista) |
| `Ctrl+Espacio` | en la query, pedir sugerencias sin escribir nada |
| `c` | conexión nueva (formulario) |
| `e` | editar la conexión o el entorno del cursor (formulario) |
| `Shift+E` | entorno nuevo en la conexión del cursor (formulario) |
| `n` | guardar el texto de la pestaña como query nueva |
| `r` | renombrar (el nombre no puede llevar `.` ni `/`) |
| `y` | duplicar la conexión, el entorno o la query |
| `x` | borrar, con confirmación; en el resultado, cancelar la consulta en curso |
| `PgDn` / `PgUp` | página siguiente / anterior del resultado |
| `Esc` | salir del estudio (las pestañas quedan) |

**Pestañas:** cada pestaña tiene su query, su conexión, su resultado y su consulta en curso, así que se puede dejar una corriendo y seguir en otra. `Enter` sobre una query del árbol va a su pestaña si ya está abierta; si no, la abre en una nueva (o en la actual si está vacía). La barra aparece con dos o más pestañas; `*` marca texto sin guardar ni ejecutar. El entorno activo es de la conexión: cambiarlo afecta a todas las pestañas que la usan.

**Memoria:** salir con `Esc` no pierde nada: al volver a `:@sql` están las mismas pestañas, con su texto y su resultado, y una consulta en curso sigue corriendo. Las pestañas duran hasta cerrar mdnav. Si al cerrarlo queda alguna sin guardar ni ejecutar, la muestra y pregunta antes de perderla.

Cada conexión puede tener varios entornos (dev, staging, prod...), cada uno con su valor. Un entorno secreto no guarda el valor en `connection.toml`: va al `.env` de la conexión, bajo el nombre del entorno en mayúsculas. En PostgreSQL y MySQL el formulario marca **Secreto** por defecto, porque el connection string suele llevar la clave; `e` permite cambiarlo después y mueve el valor de un archivo al otro. Duplicar una conexión copia la carpeta entera, `.env` incluido.

**TLS (PostgreSQL y MySQL):** para el caso común no hay que configurar nada. PostgreSQL respeta el `sslmode` del connection string: por defecto (`prefer`) usa TLS si el servidor lo soporta y si no sigue en texto plano, y el certificado se valida contra los certificados raíz del sistema. MySQL hace lo mismo a mano: intenta con TLS y, si el servidor responde que no lo soporta, reintenta sin cifrar. Para un servidor con certificado autofirmado o de una CA interna, poné **Certificado** en `no validar` en el formulario, que agrega `sslinsecure=true` (o `sslinsecure=1`) a los parámetros de la URL, por ejemplo `postgres://usuario:clave@host:5432/base?sslmode=require&sslinsecure=true`: la conexión sigue cifrada, pero no se valida quién firmó el certificado. mdnav saca ese parámetro antes de pasarle la URL al driver.

**Tablas:** `Enter` sobre la rama `Tablas` de una conexión (`Schemas` en PostgreSQL) lista sus tablas usando el entorno activo de esa conexión (o el único que tenga), y `Enter` sobre una tabla muestra sus columnas con el tipo, 🔑 si es primary key y `NOT NULL` si no acepta nulos. Mientras carga se ve `Tablas (cargando...)`, después la cantidad de tablas (o de schemas); si falla se ve el error y otro `Enter` reintenta. En SQLite salen las tablas de `sqlite_master` (sin las internas `sqlite_*`), en PostgreSQL las tablas y vistas de todos los schemas que el usuario puede leer, agrupadas por schema (`Enter` sobre un schema lo despliega), y en MySQL las de la base del connection string. La lista se carga una vez y queda en memoria hasta que salís del estudio: después `Enter` solo la pliega o la despliega, aunque cambies de entorno. Se carga un esquema por vez.

Ejecutar con `F5` escribe la query en su `.sql` si vino del árbol, y la escritura es atómica. No hay otro guardado. Si cerrás una pestaña con texto que no guardaste ni ejecutaste, pregunta `g` guardar, `d` descartar o `Esc` seguir editando; si ese texto no tiene archivo, `g` pide un nombre y lo guarda como query nueva.

Cada ejecución corre una sola sentencia y abre su propia conexión. Un `SELECT` trae el resultado de a 200 filas: `PgDn` vuelve a correr la última query ejecutada (no la que estés escribiendo) desde la fila siguiente y `PgUp` vuelve a la página anterior. La barra inferior muestra `Filas X-Y` y avisa si hay más. Un `INSERT`, `UPDATE`, `DELETE` o DDL muestra las filas afectadas. Las celdas se truncan al ancho de la columna y `NULL` se ve como `NULL`. En SQLite un blob se ve como `<blob N bytes>`; en PostgreSQL un tipo que mdnav no sabe mostrar (arrays, intervalos, `bytea`...) se ve como `<tipo no soportado>`, por ejemplo `<bytea no soportado>`; en MySQL todo valor se muestra como texto.

**Solo lectura:** la opción **Solo lectura** del formulario es por entorno, así `prod` puede tenerla y `dev` no. La base misma rechaza cualquier cambio (`INSERT`, `UPDATE`, `DELETE`, `DROP`...), y el árbol y el título de la query lo muestran con `[solo lectura]`. Evita accidentes; no reemplaza a un usuario sin permiso de escritura.

**Varias líneas:** `Enter` baja de línea y nunca ejecuta, y pegar un texto respeta sus saltos. Los números marcan las líneas de la query: una fila sin número es la continuación de una línea que no entró a lo ancho. El panel crece con la query hasta la mitad del alto.

**Copiar resultados:** una celda sola se copia tal cual y varias van separadas por tabs, listas para pegar en una planilla. Se copia el valor completo aunque en pantalla salga cortado (`…`), y solo entran las filas de la página cargada.

**Sugerencias:** mientras escribís la query aparecen los schemas y tablas que coinciden, y las columnas de las tablas que ya están en la query (también por alias: `j.`). Salen de la misma lista que el árbol, que se carga sola la primera vez que escribís.

Las consultas salen en un thread aparte: la UI no se congela. Mientras una corre, `x` en el resultado la cancela según el motor: SQLite la interrumpe directamente, PostgreSQL manda el pedido de cancelación del protocolo por una conexión aparte y MySQL abre otra conexión y ejecuta `KILL QUERY` sobre la de la consulta, así que el usuario necesita permiso para hacerlo. Si la conexión todavía no terminó de abrirse, `x` no hace nada. `Esc` sale del estudio y la deja corriendo; cerrar su pestaña la abandona sin cancelarla.

**Fuera de alcance por ahora:** otros motores además de SQLite, PostgreSQL y MySQL, cambiar el motor de una conexión desde el estudio, schemas de PostgreSQL fuera de `public` en `Tablas` y recargar `Tablas` sin salir del estudio.

## Studio KeePass

`Enter` sobre un archivo `.kdbx` del árbol abre el estudio y pide la clave maestra. `:@kp` hace lo mismo con el `.kdbx` bajo el cursor o, si no hay uno, con la última base que se abrió. Los `.kdbx` se ven en el árbol también en modo solo Markdown.

La base se abre en **solo lectura**: el estudio no crea, edita ni guarda nada.

| Tecla | Acción |
|-------|--------|
| `j` / `k` o `↑` / `↓` | mover |
| `Enter` | abrir o cerrar un grupo |
| `l` / `h` o `→` / `←` | abrir un grupo / cerrarlo o subir al grupo que lo contiene |
| `/` | buscar por título, usuario, URL, notas y tags |
| `p` | copiar la clave |
| `u` / `w` | copiar el usuario / la URL |
| `v` | mostrar u ocultar la clave de la entrada elegida |
| `Tab` | pasar el foco entre el árbol y el detalle; con el foco en el detalle, `j` / `k` mueven un cursor por sus líneas |
| `y` o `Enter` (en el detalle) | copiar el valor de la línea elegida |
| `Shift+Y` | modo selección en el detalle: `h` `j` `k` `l` mueven el cursor, `y` marca el inicio y `y` de nuevo copia; `Esc` sale |
| `PageDown` / `PageUp` | desplazar el detalle desde cualquier panel |
| `Shift+1..5` | ajustar la proporción entre paneles |
| `Shift+0` | pantalla completa del panel enfocado |
| `Shift+L` | bloquear: vuelve a pedir la clave maestra |
| `Esc` | limpiar la búsqueda o cerrar el estudio |

**Qué se cuida:**

- La clave maestra no se guarda: vive solo mientras se escribe y se borra de memoria al usarla. En la configuración queda únicamente la ruta de la última base.
- Las claves y los campos protegidos se ven como `••••••••` hasta apretar `v`, y se vuelven a ocultar al mover el cursor.
- La búsqueda no mira claves ni campos protegidos, y saltea la papelera.
- `y` y el modo selección copian solo valores: sin bordes, etiquetas ni relleno, y una línea partida por el ancho del panel sale entera. Un valor oculto no se copia; si se mostró con `v`, se copia y se trata como la clave.
- Una clave copiada se borra del portapapeles a los 15 segundos, solo si el portapapeles todavía la tiene. Al salir de mdnav se borra en el momento.
- El estudio se bloquea solo a los 5 minutos sin tocar una tecla, y al cerrarlo. Una clave maestra a medio escribir también se borra a los 5 minutos.
- El contenido de la base no pasa por el preview ni por `mdnav share`.

En Wayland todas las copias de mdnav (también `:copypath`) usan `wl-copy` (paquete `wl-clipboard`), así el texto sigue disponible al salir; las claves además se marcan como sensibles para los gestores de portapapeles.

**Fuera de alcance por ahora:** crear o editar entradas, bases que se abren con archivo de clave o YubiKey, códigos TOTP y adjuntos.

## Notas

`:@notes` abre una nota en blanco lista para escribir. Se guarda sola al dejar de escribir y al salir; una nota vacía no deja archivo. El título es la primera línea.

| Tecla | Acción |
|-------|--------|
| `Ctrl+O` o `Ctrl+F` | buscar y abrir: filtra por todo el texto, sin distinguir mayúsculas ni acentos |
| `Ctrl+N` | nota nueva |
| `Ctrl+C` | copiar la nota completa |
| `Ctrl+Z` | deshacer |
| `Ctrl+X` dos veces | en la lista, mandar la nota a la papelera |
| `Esc` | en la lista, volver a la nota; en la nota, guardar y salir |

Son archivos `.md` en `~/.config/mdnav/notes` (`%APPDATA%\mdnav\notes` en Windows); `notes_dir` en `config.toml` la cambia. Si otro programa modificó la nota abierta, mdnav guarda la suya en un archivo aparte.

## Settings

Abrí `?` → pestaña **Settings** (o **Ajustes**). Navegá con `j`/`k` y cambiá con `Enter`:

| Setting | Valores | Descripción |
|---------|---------|-------------|
| Solo Mds | ON / OFF | muestra solo `.md` en el árbol |
| Editor | nano / vim | editor que abre `Shift+E` |
| Idioma | es / en | idioma de la interfaz |
| Bookmarks | ON / OFF | muestra/oculta bookmarks en el árbol |

La configuración se guarda en:
- Windows: `%APPDATA%\mdnav\config.toml`
- Linux: `~/.config/mdnav/config.toml`

## Shell hook

Para que `Shift+G` cambie el directorio automáticamente al salir:

**PowerShell** (se configura solo con el instalador):
```powershell
mdnav --shell-hook powershell >> $PROFILE
```

**Bash:**
```bash
echo 'source <(mdnav --shell-hook bash)' >> ~/.bashrc
```

**Zsh:**
```zsh
echo 'source <(mdnav --shell-hook zsh)' >> ~/.zshrc
```

## Bookmarks

Marcá carpetas favoritas con `Shift+B` — aparecen con `★` al tope del árbol. Activar un bookmark cambia el root a esa carpeta. `:marks` abre todos los bookmarks en un popup filtrable; `:bookmarks` o Settings alternan si se ven en el arbol.

## Git visual

Cuando el root está dentro de un repo Git, el árbol muestra indicadores de estado:

| Símbolo | Estado |
|---------|--------|
| `M` | modificado |
| `A` | staged |
| `?` | nuevo sin trackear |
| `!` | ignorado |
| `R` | renombrado |
| `D` | eliminado |
| `U` | conflicto |

Usá `:gitinfo` para mostrar u ocultar estos indicadores.

## Autor

Cesar Mendoza — cesar.mendoza.77@gmail.com
