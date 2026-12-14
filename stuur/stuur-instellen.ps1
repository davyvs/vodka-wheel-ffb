# SPDX-License-Identifier: GPL-3.0-or-later
# Wheel setup for VODKA / Stuur instellen voor VODKA.
# Run: powershell -ExecutionPolicy Bypass -File stuur-instellen.ps1   (or double-click "Setup wheel.cmd")
# VODKA leest controllers in via SDL3. Een racestuur is voor SDL een joystick en geen gamepad,
# tot er een "gamepad mapping" voor bestaat. Dit script vraagt je het stuur, de pedalen en een
# paar knoppen te bedienen, en schrijft die mapping naar mapping.txt in deze map.
# De plugin plugins\stuur-ffb.asi leest mapping.txt en geeft het stuur als virtuele controller aan het spel.
#
#   stuur-instellen.ps1          wizard
#   stuur-instellen.ps1 -Test    toon live wat VODKA van het stuur zou zien
param(
    [switch]$Test,
    [int]$StepTimeout = 45,
    [int]$ButtonTimeout = 12,
    [int]$TestSeconds = 20
)
$ErrorActionPreference = 'Stop'
# Dutch on a Dutch Windows, English otherwise.
$script:NL = if ($env:STUUR_LANG) { $env:STUUR_LANG -eq 'nl' } else { (Get-UICulture).TwoLetterISOLanguageName -eq 'nl' }
function L([string]$nl, [string]$en) { if ($script:NL) { $nl } else { $en } }
$root = Split-Path -Parent $PSScriptRoot
$sdlPath = Join-Path $root 'SDL3.dll'
$mapFile = Join-Path $PSScriptRoot 'mapping.txt'

$src = @'
using System;
using System.Runtime.InteropServices;
[StructLayout(LayoutKind.Sequential)]
public struct SdlGuid { public ulong a; public ulong b; }
public static class S {
    const string L = "SDL3";
    [DllImport(L)] public static extern void SDL_SetMainReady();
    [DllImport(L)] [return: MarshalAs(UnmanagedType.I1)] public static extern bool SDL_Init(uint flags);
    [DllImport(L)] public static extern void SDL_Quit();
    [DllImport(L, CharSet = CharSet.Ansi)] [return: MarshalAs(UnmanagedType.I1)] public static extern bool SDL_SetHint(string name, string value);
    [DllImport(L)] public static extern IntPtr SDL_GetError();
    [DllImport(L)] public static extern void SDL_PumpEvents();
    [DllImport(L)] public static extern void SDL_UpdateJoysticks();
    [DllImport(L)] public static extern void SDL_UpdateGamepads();
    [DllImport(L)] public static extern IntPtr SDL_GetJoysticks(out int count);
    [DllImport(L)] public static extern void SDL_free(IntPtr p);
    [DllImport(L)] public static extern IntPtr SDL_GetJoystickNameForID(uint id);
    [DllImport(L)] public static extern SdlGuid SDL_GetJoystickGUIDForID(uint id);
    [DllImport(L)] public static extern void SDL_GUIDToString(SdlGuid g, byte[] buf, int cb);
    [DllImport(L)] [return: MarshalAs(UnmanagedType.I1)] public static extern bool SDL_IsGamepad(uint id);
    [DllImport(L)] public static extern IntPtr SDL_OpenJoystick(uint id);
    [DllImport(L)] public static extern void SDL_CloseJoystick(IntPtr j);
    [DllImport(L)] public static extern int SDL_GetNumJoystickAxes(IntPtr j);
    [DllImport(L)] public static extern int SDL_GetNumJoystickButtons(IntPtr j);
    [DllImport(L)] public static extern int SDL_GetNumJoystickHats(IntPtr j);
    [DllImport(L)] public static extern short SDL_GetJoystickAxis(IntPtr j, int axis);
    [DllImport(L)] [return: MarshalAs(UnmanagedType.I1)] public static extern bool SDL_GetJoystickButton(IntPtr j, int b);
    [DllImport(L)] public static extern byte SDL_GetJoystickHat(IntPtr j, int h);
    [DllImport(L)] public static extern IntPtr SDL_OpenGamepad(uint id);
    [DllImport(L)] public static extern void SDL_CloseGamepad(IntPtr g);
    [DllImport(L)] public static extern IntPtr SDL_GetGamepadName(IntPtr g);
    [DllImport(L)] public static extern short SDL_GetGamepadAxis(IntPtr g, int axis);
    [DllImport(L)] [return: MarshalAs(UnmanagedType.I1)] public static extern bool SDL_GetGamepadButton(IntPtr g, int button);
    public static string Str(IntPtr p) { return p == IntPtr.Zero ? "" : Marshal.PtrToStringAnsi(p); }
    public static string Guid(uint id) { var b = new byte[64]; SDL_GUIDToString(SDL_GetJoystickGUIDForID(id), b, 64); return System.Text.Encoding.ASCII.GetString(b).TrimEnd('\0'); }
    public static uint[] Ids() { int n; IntPtr p = SDL_GetJoysticks(out n); var r = new uint[n < 0 ? 0 : n]; for (int i = 0; i < r.Length; i++) r[i] = (uint)Marshal.ReadInt32(p, i * 4); if (p != IntPtr.Zero) SDL_free(p); return r; }
    public static void Pump() { SDL_PumpEvents(); SDL_UpdateJoysticks(); SDL_UpdateGamepads(); }
    public static int[] Axes(IntPtr j) { int n = SDL_GetNumJoystickAxes(j); var r = new int[n < 0 ? 0 : n]; for (int i = 0; i < r.Length; i++) r[i] = SDL_GetJoystickAxis(j, i); return r; }
    public static bool[] Buttons(IntPtr j) { int n = SDL_GetNumJoystickButtons(j); var r = new bool[n < 0 ? 0 : n]; for (int i = 0; i < r.Length; i++) r[i] = SDL_GetJoystickButton(j, i); return r; }
    public static int[] Hats(IntPtr j) { int n = SDL_GetNumJoystickHats(j); var r = new int[n < 0 ? 0 : n]; for (int i = 0; i < r.Length; i++) r[i] = SDL_GetJoystickHat(j, i); return r; }
}
'@
if (-not ('S' -as [type])) { Add-Type -TypeDefinition $src }

function Start-Sdl {
    if (-not (Test-Path $sdlPath)) { throw (L "SDL3.dll niet gevonden: $sdlPath" "SDL3.dll not found: $sdlPath") }
    # Windows finds SDL3.dll for the calls below through PATH: the VODKA folder goes first.
    $env:PATH = "$root;$env:PATH"
    try { [S]::SDL_SetMainReady() } catch { throw (L "SDL3.dll kon niet geladen worden: $sdlPath" "SDL3.dll could not be loaded: $sdlPath") }
    [void][S]::SDL_SetHint('SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS', '1')
    if (-not [S]::SDL_Init(0x200 -bor 0x2000)) { throw ((L "SDL_Init mislukt: " "SDL_Init failed: ") + [S]::Str([S]::SDL_GetError())) }
    1..40 | ForEach-Object { [S]::Pump(); Start-Sleep -Milliseconds 25 }
}
function Step-Pump([int]$Ms = 20) { [S]::Pump(); Start-Sleep -Milliseconds $Ms }
function Get-KeyPress { try { if ([Console]::KeyAvailable) { return ([Console]::ReadKey($true)).Key.ToString() } } catch { }; return '' }

# ---------------------------------------------------------------- test ----
if ($Test) {
    if (-not (Test-Path $mapFile)) { Write-Host (L "Geen mapping.txt gevonden. Voer eerst de wizard uit (zonder -Test)." "No mapping.txt found. Run the wizard first (without -Test)."); exit 1 }
    $lines = @(Get-Content $mapFile | ForEach-Object { $_.Trim() } | Where-Object { $_ })
    [Environment]::SetEnvironmentVariable('SDL_GAMECONTROLLERCONFIG', [string]::Join([string][char]10, $lines), 'Process')
    Start-Sdl
    $btnNames = 'A', 'B', 'X', 'Y', 'View', 'Guide', 'Menu', 'LS', 'RS', 'LB', 'RB', 'Omhoog', 'Omlaag', 'Links', 'Rechts'
    $mapGuids = @($lines | ForEach-Object { $_.Split(',')[0] })
    $pads = @()
    foreach ($id in [S]::Ids()) {
        if (-not [S]::SDL_IsGamepad($id)) { continue }
        $g = [S]::SDL_OpenGamepad($id)
        if ($g -eq [IntPtr]::Zero) { continue }
        $j = [S]::SDL_OpenJoystick($id)
        $pads += [pscustomobject]@{ Id = $id; H = $g; J = $j; Name = [S]::Str([S]::SDL_GetGamepadName($g)); Wheel = ($mapGuids -contains [S]::Guid($id)); Buttons = [S]::SDL_GetNumJoystickButtons($j) }
    }
    Write-Host ((L "Gamepads volgens deze mapping: " "Gamepads with this mapping: ") + (($pads | ForEach-Object { $_.Name }) -join ' | '))
    $all = @($pads | Where-Object Wheel)
    if ($all.Count -eq 0) { Write-Host (L "Het stuur wordt NIET herkend met deze mapping. Staat het aan, en in dezelfde modus als tijdens het instellen?" "The wheel is NOT recognised with this mapping. Is it on, and in the same mode as during setup?"); [S]::SDL_Quit(); exit 2 }
    # Een stuurbasis kan zich als twee apparaten met dezelfde ID melden. Het echte heeft de meeste knoppen.
    # Losse pedalen zijn een eigen gamepad met alleen gas en rem.
    $wheelGuids = @($lines | Where-Object { $_ -match ',leftx:' } | ForEach-Object { $_.Split(',')[0] })
    $wheel = $all | Where-Object { $wheelGuids -contains [S]::Guid($_.Id) } | Sort-Object Buttons -Descending | Select-Object -First 1
    if (-not $wheel) { $wheel = $all | Sort-Object Buttons -Descending | Select-Object -First 1 }
    $twins = @($all | Where-Object { $_.Id -ne $wheel.Id -and [S]::Guid($_.Id) -eq [S]::Guid($wheel.Id) })
    Write-Host (L "Beweeg het stuur, trap elk pedaal in en druk op knoppen ($TestSeconds s)..." "Turn the wheel, press each pedal and some buttons ($TestSeconds s)...")
    $sw = [Diagnostics.Stopwatch]::StartNew(); $txt = ''
    while ($sw.Elapsed.TotalSeconds -lt $TestSeconds) {
        Step-Pump 40
        $lx = [S]::SDL_GetGamepadAxis($wheel.H, 0)
        $lt = ($all | Where-Object { $twins -notcontains $_ } | ForEach-Object { [S]::SDL_GetGamepadAxis($_.H, 4) } | Measure-Object -Maximum).Maximum
        $rt = ($all | Where-Object { $twins -notcontains $_ } | ForEach-Object { [S]::SDL_GetGamepadAxis($_.H, 5) } | Measure-Object -Maximum).Maximum
        $bt = (0..14 | Where-Object { [S]::SDL_GetGamepadButton($wheel.H, $_) } | ForEach-Object { $btnNames[$_] }) -join ' '
        $txt = (L "stuur {0,5:N0}%  gas {1,3:N0}%  rem {2,3:N0}%  knoppen: {3}" "wheel {0,5:N0}%  gas {1,3:N0}%  brake {2,3:N0}%  buttons: {3}") -f ($lx / 327.67), ($rt / 327.67), ($lt / 327.67), $bt
        Write-Host ("`r" + $txt.PadRight(78)) -NoNewline
    }
    Write-Host ''
    Write-Host ((L "eindstand: " "final: ") + $txt)
    foreach ($p in $twins) {
        $lt = [S]::SDL_GetGamepadAxis($p.H, 4); $rt = [S]::SDL_GetGamepadAxis($p.H, 5)
        Write-Host ((L "(leeg tweelingapparaat van de basis: gas {0:N0}%  rem {1:N0}%)" "(empty twin device of the base: gas {0:N0}%  brake {1:N0}%)") -f ($rt / 327.67), ($lt / 327.67))
    }
    foreach ($p in $pads) { [S]::SDL_CloseGamepad($p.H) }
    [S]::SDL_Quit()
    exit 0
}

# -------------------------------------------------------------- wizard ----
# Assen kunnen een verouderde waarde (0) tonen tot ze voor het eerst bewegen. Daarom werkt de wizard
# met "indrukken en vasthouden" en daarna "loslaten", en meet hij beide standen terwijl de as net bewogen heeft.

function New-AxisTracker($Devs) {
    $t = @{}
    foreach ($d in $Devs) { $t[$d.Id] = @{ Start = [S]::Axes($d.H); First = @{}; Last = @{}; Since = @{} } }
    return $t
}

function Find-HeldAxis {
    # Geeft de as (buiten $Skip) die minstens $Threshold van zijn beginstand is en $HoldMs stilstaat.
    param($Devs, $Tracker, [hashtable]$Skip, [int]$Threshold, [int]$HoldMs, $Clock)
    $best = $null
    foreach ($d in $Devs) {
        $t = $Tracker[$d.Id]; $ax = [S]::Axes($d.H)
        for ($i = 0; $i -lt $ax.Length; $i++) {
            if ($Skip.ContainsKey("$($d.Id):$i")) { continue }
            $v = $ax[$i]
            if (-not $t.First.ContainsKey($i)) {
                if ([Math]::Abs($v - $t.Start[$i]) -gt 300) { $t.First[$i] = $v; $t.Last[$i] = $v; $t.Since[$i] = $Clock.ElapsedMilliseconds }
                continue
            }
            if ([Math]::Abs($v - $t.Last[$i]) -gt 1500) { $t.Last[$i] = $v; $t.Since[$i] = $Clock.ElapsedMilliseconds }
            $away = [Math]::Abs($v - $t.First[$i])
            if ($away -ge $Threshold -and ($Clock.ElapsedMilliseconds - $t.Since[$i]) -ge $HoldMs) {
                if (-not $best -or $away -gt $best.Away) { $best = @{ Dev = $d; Axis = $i; Value = $v; First = $t.First[$i]; Away = $away } }
            }
        }
    }
    return $best
}

function Read-AxisGesture {
    # Stap 1: wacht tot een as ingedrukt en vastgehouden wordt. Stap 2: wacht tot hij is losgelaten.
    param($Devs, [hashtable]$Skip, [int]$Threshold, [int]$TimeoutSec, [string]$ReleaseText)
    $clock = [Diagnostics.Stopwatch]::StartNew(); $tracker = New-AxisTracker $Devs; $hit = $null
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSec -and -not $hit) {
        Step-Pump 20
        if ((Get-KeyPress) -eq 'Q') { return 'quit' }
        $hit = Find-HeldAxis -Devs $Devs -Tracker $tracker -Skip $Skip -Threshold $Threshold -HoldMs 500 -Clock $clock
    }
    if (-not $hit) { return $null }
    Write-Host "    $ReleaseText"
    $d = $hit.Dev; $a = $hit.Axis; $pressed = $hit.Value; $rest = $hit.First
    $rel = [Diagnostics.Stopwatch]::StartNew(); $last = $pressed; $since = 0
    $released = $false
    while ($rel.Elapsed.TotalSeconds -lt 15) {
        Step-Pump 20
        $v = ([S]::Axes($d.H))[$a]
        # Wie nog verder doordrukt, verlegt de ingedrukte stand (dat is geen loslaten).
        if ([Math]::Abs($v - $hit.First) -gt [Math]::Abs($pressed - $hit.First)) { $pressed = $v }
        if ([Math]::Abs($v - $last) -gt 1500) { $last = $v; $since = $rel.ElapsedMilliseconds; continue }
        # Losgelaten = stil, en minstens halverwege terug richting de beginstand.
        $back = [Math]::Abs($v - $hit.First) -lt ([Math]::Abs($pressed - $hit.First) * 0.5)
        if ($back -and [Math]::Abs($v - $pressed) -ge ($Threshold * 0.6) -and ($rel.ElapsedMilliseconds - $since) -ge 400) { $rest = $v; $released = $true; break }
    }
    if (-not $released) { return 'norelease' }
    return @{ Dev = $d; Axis = $a; Rest = $rest; Pressed = $pressed }
}

function Wait-Input {
    # Wacht op een nieuwe knopdruk, hat-richting of ingedrukte as op het stuur. Geeft de SDL-notatie terug.
    param($Dev, [hashtable]$SkipAxes, [hashtable]$Used, [int]$TimeoutSec)
    $b0 = [S]::Buttons($Dev.H); $h0 = [S]::Hats($Dev.H)
    $clock = [Diagnostics.Stopwatch]::StartNew(); $tracker = New-AxisTracker @($Dev)
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSec) {
        Step-Pump 15
        $k = Get-KeyPress
        if ($k -eq 'Q') { return 'quit' }
        if ($k -eq 'S') { return 'skip' }
        $b = [S]::Buttons($Dev.H)
        for ($i = 0; $i -lt $b.Length; $i++) {
            if ($b[$i] -and -not $b0[$i] -and -not $Used.ContainsKey("b$i")) { return "b$i" }
            if (-not $b[$i]) { $b0[$i] = $false }
        }
        $h = [S]::Hats($Dev.H)
        for ($i = 0; $i -lt $h.Length; $i++) {
            if ($h[$i] -ne $h0[$i] -and (1, 2, 4, 8) -contains $h[$i] -and -not $Used.ContainsKey("h$i.$($h[$i])")) { return "h$i.$($h[$i])" }
            if ($h[$i] -eq 0) { $h0[$i] = 0 }
        }
        $hit = Find-HeldAxis -Devs @($Dev) -Tracker $tracker -Skip $SkipAxes -Threshold 16000 -HoldMs 300 -Clock $clock
        if ($hit -and [Math]::Abs($hit.Value) -ge 16000) {
            # Halve as in de drukrichting: bij waarde 0 telt hij niet als ingedrukt.
            $name = if ($hit.Value -lt 0) { "-a$($hit.Axis)" } else { "+a$($hit.Axis)" }
            if (-not $Used.ContainsKey($name)) { return $name }
        }
    }
    return 'skip'
}

function Wait-Release($Dev, [string]$Name) {
    $sw = [Diagnostics.Stopwatch]::StartNew(); $start = $null
    while ($sw.Elapsed.TotalSeconds -lt 3) {
        Step-Pump 20
        if ($Name -match '^b(\d+)$') { if (-not ([S]::Buttons($Dev.H))[[int]$Matches[1]]) { return } }
        elseif ($Name -match '^h(\d+)\.') { if (([S]::Hats($Dev.H))[[int]$Matches[1]] -eq 0) { return } }
        elseif ($Name -match 'a(\d+)$') {
            $v = ([S]::Axes($Dev.H))[[int]$Matches[1]]
            if ($null -eq $start) { $start = $v }
            if ([Math]::Abs($v - $start) -ge 12000) { return }
        }
        else { return }
    }
}

function Get-PedalExpr([int]$Axis, [int]$Rest, [int]$Pressed) {
    if ([Math]::Abs($Rest) -lt 9000) { if ($Pressed -gt $Rest) { return "+a$Axis" } else { return "-a$Axis" } }
    if ($Rest -gt 0) { return "a$Axis~" }
    return "a$Axis"
}

function Stop-Wizard([string]$Message) {
    Write-Host "    $Message"
    Write-Host (L '    Er is niets opgeslagen.' '    Nothing was saved.')
    [S]::SDL_Quit()
    exit 1
}

Write-Host ''
Write-Host (L '=== Stuur instellen voor VODKA ===' '=== Wheel setup for VODKA ===')
if (Get-Process vodka -ErrorAction SilentlyContinue) {
    Write-Host (L 'Let op: het spel draait en houdt het stuur bezet. Sluit het spel eerst.' 'Note: the game is running and holds the wheel. Close the game first.')
}
Write-Host (L 'Toetsen tijdens de knoppenstappen:  S = overslaan   Q = stoppen en opslaan wat er is' 'Keys during the button steps:  S = skip   Q = stop and save what is there')
Write-Host ''
Start-Sdl
$devs = @()
foreach ($id in [S]::Ids()) {
    if ([S]::SDL_IsGamepad($id)) { continue }
    # Een apparaat dat bij het openen alleen nullen geeft, heeft zijn beginstand soms gemist: open het dan opnieuw.
    $h = [IntPtr]::Zero
    for ($try = 0; $try -lt 4; $try++) {
        $h = [S]::SDL_OpenJoystick($id)
        if ($h -eq [IntPtr]::Zero) { break }
        1..15 | ForEach-Object { Step-Pump 20 }
        if (@([S]::Axes($h) | Where-Object { $_ -ne 0 }).Count -gt 0 -or $try -eq 3) { break }
        [S]::SDL_CloseJoystick($h); $h = [IntPtr]::Zero
        1..5 | ForEach-Object { Step-Pump 20 }
    }
    if ($h -eq [IntPtr]::Zero) { continue }
    $devs += [pscustomobject]@{ Id = $id; H = $h; Name = [S]::Str([S]::SDL_GetJoystickNameForID($id)); Guid = [S]::Guid($id) }
}
if ($devs.Count -eq 0) { Write-Host (L 'Geen stuur of joystick gevonden. Staat het stuur aan en is het via usb verbonden?' 'No wheel or joystick found. Is the wheel on and connected over USB?'); [S]::SDL_Quit(); exit 1 }
Write-Host (L 'Gevonden apparaten:' 'Devices found:')
foreach ($d in $devs) { Write-Host ((L "  - {0}  ({1} assen, {2} knoppen)" "  - {0}  ({1} axes, {2} buttons)") -f $d.Name, ([S]::Axes($d.H)).Length, ([S]::Buttons($d.H)).Length) }
Write-Host ''
Write-Host (L 'Opwarmen: trap elk pedaal een keer helemaal in en laat los. Zet daarna het stuur recht.' 'Warm-up: press each pedal fully once and let go. Then centre the wheel.')
for ($s = 8; $s -ge 1; $s--) { Write-Host ("`r    " + (L "nog $s s ... " "$s s left ... ")) -NoNewline; 1..50 | ForEach-Object { Step-Pump 20 } }
Write-Host ("`r    " + (L "klaar.        " "done.         "))

Write-Host ''
Write-Host (L '[1] Draai het stuur ver naar LINKS en houd het daar vast...' '[1] Turn the wheel far to the LEFT and hold it there...')
$steer = Read-AxisGesture -Devs $devs -Skip @{} -Threshold 15000 -TimeoutSec $StepTimeout -ReleaseText (L 'Gezien. Zet het stuur weer recht.' 'Got it. Centre the wheel again.')
if ($steer -eq 'norelease') { Stop-Wizard (L 'Het stuur kwam niet terug naar het midden.' 'The wheel did not come back to the centre.') }
if (-not $steer -or $steer -eq 'quit') { Stop-Wizard (L 'Geen stuurbeweging gezien.' 'No steering movement seen.') }
$wheel = $steer.Dev
$steerExpr = if ($steer.Pressed -lt $steer.Rest) { "a$($steer.Axis)" } else { "a$($steer.Axis)~" }
Write-Host ((L "    Stuur = {0}, as {1}" "    Wheel = {0}, axis {1}") -f $wheel.Name, $steer.Axis)
$skip = @{ "$($wheel.Id):$($steer.Axis)" = $true }

Write-Host ''
Write-Host (L '[2] Trap het GASPEDAAL helemaal in en houd het ingetrapt...' '[2] Press the THROTTLE fully and hold it...')
$gas = Read-AxisGesture -Devs $devs -Skip $skip -Threshold 12000 -TimeoutSec $StepTimeout -ReleaseText (L 'Gezien. Laat het gaspedaal los.' 'Got it. Release the throttle.')
if ($gas -eq 'norelease') { Stop-Wizard (L 'Het loslaten van het gaspedaal is niet gezien. Start de wizard opnieuw en houd het pedaal pas ingetrapt als erom gevraagd wordt.' 'The throttle was not seen released. Run the wizard again and only hold the pedal when asked.') }
if (-not $gas -or $gas -eq 'quit') { Stop-Wizard (L 'Geen pedaal gezien.' 'No pedal seen.') }
$gasExpr = Get-PedalExpr $gas.Axis $gas.Rest $gas.Pressed
$where = if ($gas.Dev.Id -ne $wheel.Id) { "  [$($gas.Dev.Name)]" } else { '' }
Write-Host (((L "    Gas = as {0}  (los {1}, ingetrapt {2})" "    Throttle = axis {0}  (released {1}, pressed {2})") -f $gas.Axis, $gas.Rest, $gas.Pressed) + $where)
if ($gasExpr -notmatch '^[+-]') { $skip["$($gas.Dev.Id):$($gas.Axis)"] = $true }

Write-Host ''
Write-Host (L '[3] Trap het REMPEDAAL stevig in en houd het ingetrapt...' '[3] Press the BRAKE firmly and hold it...')
$brake = Read-AxisGesture -Devs $devs -Skip $skip -Threshold 12000 -TimeoutSec $StepTimeout -ReleaseText (L 'Gezien. Laat het rempedaal los.' 'Got it. Release the brake.')
if ($brake -eq 'norelease') { Stop-Wizard (L 'Het loslaten van het rempedaal is niet gezien. Start de wizard opnieuw en houd het pedaal pas ingetrapt als erom gevraagd wordt.' 'The brake was not seen released. Run the wizard again and only hold the pedal when asked.') }
if (-not $brake -or $brake -eq 'quit') { Stop-Wizard (L 'Geen rempedaal gezien.' 'No brake pedal seen.') }
$brakeExpr = Get-PedalExpr $brake.Axis $brake.Rest $brake.Pressed
if ($brake.Dev.Id -eq $gas.Dev.Id -and $brakeExpr -eq $gasExpr) { Stop-Wizard (L 'Dat was hetzelfde pedaal als het gas. Start de wizard opnieuw.' 'That was the same pedal as the throttle. Run the wizard again.') }
$where = if ($brake.Dev.Id -ne $wheel.Id) { "  [$($brake.Dev.Name)]" } else { '' }
Write-Host (((L "    Rem = as {0}  (los {1}, ingetrapt {2})" "    Brake = axis {0}  (released {1}, pressed {2})") -f $brake.Axis, $brake.Rest, $brake.Pressed) + $where)
$skip["$($gas.Dev.Id):$($gas.Axis)"] = $true
$skip["$($brake.Dev.Id):$($brake.Axis)"] = $true

# Bindings per device: the wheel gets steering and buttons; gas and brake go to the device they are on.
$parts = New-Object System.Collections.Generic.List[string]
$parts.Add("leftx:$steerExpr")
$extra = [ordered]@{}
foreach ($pedal in @(@{ K = 'righttrigger'; E = $gasExpr; D = $gas.Dev }, @{ K = 'lefttrigger'; E = $brakeExpr; D = $brake.Dev })) {
    if ($pedal.D.Id -eq $wheel.Id) { $parts.Add("$($pedal.K):$($pedal.E)"); continue }
    if (-not $extra.Contains($pedal.D.Id)) { $extra[$pedal.D.Id] = @{ Dev = $pedal.D; Parts = New-Object System.Collections.Generic.List[string] } }
    $extra[$pedal.D.Id].Parts.Add("$($pedal.K):$($pedal.E)")
}
$used = @{}
$ask = @(
    @{ K = 'a'; T = 'A' }, @{ K = 'b'; T = 'B' }, @{ K = 'x'; T = 'X' }, @{ K = 'y'; T = 'Y' },
    @{ K = 'leftshoulder'; T = 'LB' }, @{ K = 'rightshoulder'; T = 'RB' },
    @{ K = 'start'; T = (L 'Menu (pauze)' 'Menu (pause)') }, @{ K = 'back'; T = 'View' },
    @{ K = 'leftstick'; T = (L 'LS (linkerstick indrukken)' 'LS (left stick click)') }, @{ K = 'rightstick'; T = (L 'RS (rechterstick indrukken)' 'RS (right stick click)') },
    @{ K = 'dpup'; T = (L 'D-pad OMHOOG' 'D-pad UP') }
)
Write-Host ''
Write-Host (L 'Nu de knoppen. Druk telkens op de knop, flipper of het pedaal op het stuur dat je voor die Xbox-knop wilt.' 'Now the buttons. Each time, press the button, paddle or pedal on the wheel you want for that Xbox button.')
Write-Host (L "Geen invoer binnen $ButtonTimeout s (of toets S) = overslaan." "No input within $ButtonTimeout s (or key S) = skip.")
$n = 4
$queue = New-Object System.Collections.Generic.Queue[object]
foreach ($a in $ask) { $queue.Enqueue($a) }
while ($queue.Count -gt 0) {
    $a = $queue.Dequeue()
    Write-Host ''
    Write-Host ((L "[{0}] Knop voor {1} ..." "[{0}] Button for {1} ...") -f $n, $a.T); $n++
    $r = Wait-Input -Dev $wheel -SkipAxes $skip -Used $used -TimeoutSec $ButtonTimeout
    if ($r -eq 'quit') { break }
    if ($r -eq 'skip') { Write-Host (L '    overgeslagen' '    skipped'); continue }
    if ($a.K -eq 'dpup' -and $r -match '^h(\d+)\.') {
        $hat = $Matches[1]
        foreach ($p in @(@('dpup', 1), @('dpright', 2), @('dpdown', 4), @('dpleft', 8))) { $parts.Add("$($p[0]):h$hat.$($p[1])"); $used["h$hat.$($p[1])"] = $true }
        Write-Host (L "    D-pad = hat $hat (alle vier de richtingen)" "    D-pad = hat $hat (all four directions)")
    } else {
        $parts.Add("$($a.K):$r"); $used[$r] = $true
        Write-Host "    $($a.T) = $r"
        if ($a.K -eq 'dpup') { foreach ($x in @(@{ K = 'dpdown'; T = (L 'D-pad OMLAAG' 'D-pad DOWN') }, @{ K = 'dpleft'; T = (L 'D-pad LINKS' 'D-pad LEFT') }, @{ K = 'dpright'; T = (L 'D-pad RECHTS' 'D-pad RIGHT') })) { $queue.Enqueue($x) } }
    }
    Wait-Release $wheel $r
}

$name = ('Stuur ' + ($wheel.Name -replace '[,:]', ' ')).Trim()
$mapping = "$($wheel.Guid),$name," + ($parts -join ',') + ','
$out = @($mapping)
# Fanatec-bases melden zich in pc-modus als 0020 en in de V2.5-compatibiliteitsmodus als 0004, met dezelfde indeling.
# Schrijf de mapping voor beide, zodat hij in beide modi geldt.
$g = $wheel.Guid
if ($g.Length -eq 32 -and $g.Substring(8, 4) -eq 'b70e' -and ('2000', '0400') -contains $g.Substring(16, 4)) {
    $other = if ($g.Substring(16, 4) -eq '2000') { '0400' } else { '2000' }
    $out += ($g.Substring(0, 16) + $other + $g.Substring(20)) + ",$name," + ($parts -join ',') + ','
}
# Pedals (or anything else) on their own USB connection: a line of their own.
foreach ($e in $extra.Values) {
    $pname = ('Pedals ' + ($e.Dev.Name -replace '[,:]', ' ')).Trim()
    $line = "$($e.Dev.Guid),$pname," + ($e.Parts -join ',') + ','
    $out += $line
    $mapping += "`r`n" + $line
}
[IO.File]::WriteAllText($mapFile, ($out -join "`r`n") + "`r`n", (New-Object System.Text.ASCIIEncoding))
foreach ($d in $devs) { [S]::SDL_CloseJoystick($d.H) }
[S]::SDL_Quit()
Write-Host ''
Write-Host ((L "Opgeslagen in " "Saved to ") + $mapFile)
Write-Host $mapping
Write-Host ''
Write-Host (L '=== Test: zo leest de plugin het stuur ===' '=== Test: how the plugin reads the wheel ===')
& powershell -NoProfile -ExecutionPolicy Bypass -File $PSCommandPath -Test -TestSeconds $TestSeconds
Write-Host ''
Write-Host (L 'Klaar. De plugin (plugins\stuur-ffb.asi) leest mapping.txt bij de volgende start van het spel; de gewone launcher volstaat.' 'Done. The plugin (plugins\stuur-ffb.asi) reads mapping.txt the next time the game starts; the normal launcher is fine.')
