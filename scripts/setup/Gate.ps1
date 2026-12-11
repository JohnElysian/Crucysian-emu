# The window Setup and the LAN client's setup share: the jump gate, its dial and its
# stars, the words and buttons under it, and the screens both of them show. The script
# that loads this keeps every word it shows in $T, and $StepList (its progress dots).

$Q = [string][char]0x2019   # typographic apostrophe; PowerShell treats it as a quote in '...' strings
# The screens both show.
$SharedWords = @{
    oldpc     = @{ Title = "This PC can${Q}t run Crucysian"; Line = 'It needs 64-bit Windows 10 or 11.'; Primary = 'Close' }
    space     = @{ Title = 'Not enough space'; Primary = 'Check again' }
    offline   = @{ Title = 'No internet connection'; Line = 'Connect to the internet, then try again. Nothing is lost.'; Primary = 'Try again' }
    eveopen   = @{ Title = 'Close EVE first'; Line = "We${Q}ll carry on as soon as it${Q}s closed." }
    download  = @{ Title = 'Downloading your EVE client'; Fine = "If anything stops, we${Q}ll carry on from here." }
    unpack    = @{ Title = 'Unpacking your EVE client'; Line = 'Almost there.' }
    verify    = @{ Title = 'Checking your EVE client'; Line = 'Making sure every file is right.' }
    dlstopped = @{ Title = 'The download stopped'; Line = "Check your internet, then try again. We${Q}ll carry on from where it stopped."; Primary = 'Try again' }
    dlbad     = @{ Title = "The download didn${Q}t check out"; Line = "We removed it. Try again and we${Q}ll fetch a fresh copy."; Primary = 'Try again' }
    failed    = @{ Title = 'Something went wrong'; Primary = 'Try again' }
    stop      = @{ Title = 'Stop setting up?'; Line = 'You can carry on later.'; Keep = 'Keep going'; Stop = 'Stop' }
}

$UI = @{}
$motion = [Windows.SystemParameters]::ClientAreaAnimation -and -not $RenderTo
function Find-UI([string]$Name) { $window.FindName($Name) }

function Set-Line([string]$Text) {
    if ($headless) { if ($Text -ne $S.LastLine) { Write-SetupLog "line: $Text"; $S.LastLine = $Text }; return }
    $UI.Line.Text = $Text
}
function Set-Chip([int]$Index, [string]$State) {
    if ($headless) { return }
    (Find-UI "ChipWait$Index").Visibility = if ($State -eq 'wait') { 'Visible' } else { 'Collapsed' }
    (Find-UI "ChipNow$Index").Visibility = if ($State -eq 'now') { 'Visible' } else { 'Collapsed' }
    (Find-UI "ChipDone$Index").Visibility = if ($State -eq 'done') { 'Visible' } else { 'Collapsed' }
    (Find-UI "ChipText$Index").Foreground = New-Brush $(switch ($State) { 'done' { '#C9D5E0' } 'now' { '#F3F7FB' } default { '#56636F' } })
}
function New-Brush([string]$Color) { $b = New-Object Windows.Media.SolidColorBrush ([Windows.Media.ColorConverter]::ConvertFromString($Color)); $b.Freeze(); $b }
function New-Animation([double]$To, [double]$Seconds, [double]$From = [double]::NaN, [double]$Delay = 0, [switch]$Ease) {
    $a = New-Object Windows.Media.Animation.DoubleAnimation
    $a.To = $To
    if (-not [double]::IsNaN($From)) { $a.From = $From }
    $a.Duration = [Windows.Duration]::new([TimeSpan]::FromSeconds($Seconds))
    $a.BeginTime = [TimeSpan]::FromSeconds($Delay)
    if ($Ease) { $e = New-Object Windows.Media.Animation.CubicEase; $e.EasingMode = 'EaseOut'; $a.EasingFunction = $e }
    $a
}
# Moves a value to its target: a short animation, or at once with reduced motion.
function Set-Animated($Target, $Property, [double]$To, [double]$Seconds = 0.4, [double]$Delay = 0) {
    if ($motion) { $Target.BeginAnimation($Property, (New-Animation $To $Seconds -Delay $Delay -Ease)) }
    else { $Target.BeginAnimation($Property, $null); $Target.SetValue($Property, $To) }
}

# The dial follows measured progress only, and never goes back within one task.
function Set-Dial([double]$Fraction, [switch]$Reset) {
    $Fraction = [Math]::Max(0.0, [Math]::Min(1.0, $Fraction))
    if ($Reset) { $S.Dial = $Fraction; if (-not $headless) { $UI.DialValue.BeginAnimation([Windows.Controls.Primitives.RangeBase]::ValueProperty, $null); $UI.DialValue.Value = $Fraction }; return }
    if ($Fraction -le $S.Dial) { return }
    $S.Dial = $Fraction
    if ($headless) { return }
    $UI.Ring.Visibility = 'Visible'
    $current = $UI.DialValue.Value
    $UI.DialValue.BeginAnimation([Windows.Controls.Primitives.RangeBase]::ValueProperty, $null)
    $UI.DialValue.Value = $current
    if ($motion) { $UI.DialValue.BeginAnimation([Windows.Controls.Primitives.RangeBase]::ValueProperty, (New-Animation $Fraction 0.35 -From $current -Ease)) }
    else { $UI.DialValue.Value = $Fraction }
}
function Update-Dots {
    if ($headless -or $UI.Dots.Visibility -ne 'Visible') { return }
    $current = Get-CurrentStep
    for ($n = 0; $n -lt $StepList.Count; $n++) {
        $i = $StepList[$n]
        $dot = $UI.DotList[$n]
        if ($S.Step[$i] -ge 1) { $dot.Width = 6; $dot.Background = $UI.DotOn }
        elseif ($i -eq $current) {
            $dot.Width = 20
            $f = $S.Step[$i]
            $g = New-Object Windows.Media.LinearGradientBrush
            $g.StartPoint = '0,0'; $g.EndPoint = '1,0'
            foreach ($stop in @(@('#BFE3FF', 0), @('#BFE3FF', $f), @('#40BFE3FF', $f), @('#40BFE3FF', 1))) { $g.GradientStops.Add((New-Object Windows.Media.GradientStop ([Windows.Media.ColorConverter]::ConvertFromString($stop[0])), $stop[1])) }
            $dot.Background = $g
        } else { $dot.Width = 6; $dot.Background = $UI.DotOff }
    }
}

# Gate modes: dormant (faint core), dim (no core), lit (glowing core), charging (dial, core follows progress),
# open (core lit and blooming: the Ready moment).
function Set-GateMode([string]$Mode) {
    if ($S.Mode -eq $Mode) { return }
    $previous = $S.Mode
    $S.Mode = $Mode
    if ($headless) { return }
    $opacity = [Windows.UIElement]::OpacityProperty
    foreach ($el in @($UI.GateCore, $UI.CoreGlow)) { $el.BeginAnimation($opacity, $null); [Windows.Data.BindingOperations]::ClearBinding($el, $opacity) }
    switch ($Mode) {
        'charging' {
            foreach ($pair in @(@($UI.GateCore, $UI.CoreFollow), @($UI.CoreGlow, $UI.GlowFollow))) {
                $binding = New-Object Windows.Data.Binding('Value'); $binding.Source = $UI.DialValue; $binding.Converter = $pair[1]
                [void][Windows.Data.BindingOperations]::SetBinding($pair[0], $opacity, $binding)
            }
            Set-Animated $UI.Dial $opacity 1 0.4
        }
        'open' {
            Set-Animated $UI.Dial $opacity 0 0.35
            if ($previous -ne 'open') { Start-ReadyMoment } else { $UI.GateCore.Opacity = 1; $UI.CoreGlow.Opacity = 0.9 }
        }
        'lit' {
            # Waiting for the player: the core glows. With motion on, a signal lights it.
            $UI.GateCore.Opacity = $(if ($motion) { 0.07 } else { 0.62 }); $UI.CoreGlow.Opacity = $(if ($motion) { 0.12 } else { 0.55 })
            Set-Animated $UI.Dial $opacity 0 0.3; Set-Animated $UI.Limb $opacity 0.8 0.9
        }
        'dim' { $UI.GateCore.Opacity = 0; $UI.CoreGlow.Opacity = 0.05; Set-Animated $UI.Dial $opacity 0 0.3; Set-Animated $UI.Limb $opacity 0.55 0.6 }
        default { $UI.GateCore.Opacity = 0.07; $UI.CoreGlow.Opacity = 0.12; Set-Animated $UI.Dial $opacity 0 0.3; Set-Animated $UI.Limb $opacity 0.55 0.6 }
    }
}
# The Ready moment: the core ignites, light blooms out of the gate, a single soft
# wave leaves the aperture, the horizon brightens, then the words arrive. About two
# seconds, once; with reduced motion the end state appears at once.
function Start-ReadyMoment {
    $opacity = [Windows.UIElement]::OpacityProperty
    $sx = [Windows.Media.ScaleTransform]::ScaleXProperty; $sy = [Windows.Media.ScaleTransform]::ScaleYProperty
    if (-not $motion) {
        $UI.GateCore.Opacity = 1; $UI.CoreGlow.Opacity = 0.9; $UI.Limb.Opacity = 1; $UI.Shockwave.Opacity = 0
        return
    }
    $UI.GateCore.BeginAnimation($opacity, (New-Animation 1 1.4 -Ease))
    $UI.CoreScale.BeginAnimation($sx, (New-Animation 1 1.6 -From 0.82 -Ease)); $UI.CoreScale.BeginAnimation($sy, (New-Animation 1 1.6 -From 0.82 -Ease))
    $UI.CoreGlow.BeginAnimation($opacity, (New-Animation 0.9 1.8 -Ease))
    $UI.GlowScale.BeginAnimation($sx, (New-Animation 1 2.2 -From 0.55 -Ease)); $UI.GlowScale.BeginAnimation($sy, (New-Animation 1 2.2 -From 0.55 -Ease))
    $wave = New-Animation 0 1.6 -From 0.75 -Delay 0.35; $UI.Shockwave.BeginAnimation($opacity, $wave)
    $UI.ShockScale.BeginAnimation($sx, (New-Animation 3.4 1.6 -From 1 -Delay 0.35 -Ease)); $UI.ShockScale.BeginAnimation($sy, (New-Animation 3.4 1.6 -From 1 -Delay 0.35 -Ease))
    $UI.Limb.BeginAnimation($opacity, (New-Animation 1 1.8 -Delay 0.4 -Ease))
    $UI.Copy.BeginAnimation($opacity, (New-Animation 1 0.7 -From 0 -Delay 1.0 -Ease))
    $UI.CopyShift.BeginAnimation([Windows.Media.TranslateTransform]::YProperty, (New-Animation 0 0.7 -From 10 -Delay 1.0 -Ease))
    $S.ReadyMomentAt = [DateTime]::UtcNow
}

function Show-Screen {
    param([string]$Key, [string]$Mode = 'dormant', [AllowNull()][string]$Name, [AllowNull()][string]$Line, [AllowNull()][string]$Fine, [scriptblock]$Primary, [scriptblock]$Secondary, [switch]$Chips, [switch]$Dots, [double]$Dial = -1)
    # -Name fills the {0} of a screen whose words name something.
    $copy = $T[$Key].Clone()
    if ($Name) { foreach ($part in 'Title', 'Line') { if ($copy[$part]) { $copy[$part] = $copy[$part] -f $Name } } }
    $S.Screen = $Key
    $S.Primary = $Primary; $S.Secondary = $Secondary
    $lineText = if ($PSBoundParameters.ContainsKey('Line') -and $Line) { $Line } else { [string]$copy.Line }
    $fineText = if ($PSBoundParameters.ContainsKey('Fine')) { $Fine } else { [string]$copy.Fine }
    if ($Dial -ge 0) { Set-Dial $Dial -Reset }
    if ($headless) {
        Write-SetupLog "screen: $Key - $($copy.Title) | $lineText"
        $S.LastLine = $lineText
        Set-GateMode $Mode
        return
    }
    $UI.Title.Text = [string]$copy.Title
    $UI.Line.Text = $lineText
    $UI.Line.Visibility = if ($lineText) { 'Visible' } else { 'Collapsed' }
    $UI.Fine.Text = [string]$fineText
    $UI.Fine.Visibility = if ($fineText) { 'Visible' } else { 'Collapsed' }
    $UI.Chips.Visibility = if ($Chips) { 'Visible' } else { 'Collapsed' }
    $UI.Dots.Visibility = if ($Dots) { 'Visible' } else { 'Collapsed' }
    $UI.Primary.Visibility = if ($copy.Primary -and $Primary) { 'Visible' } else { 'Collapsed' }
    $UI.Primary.Content = [string]$copy.Primary
    [Windows.Automation.AutomationProperties]::SetName($UI.Primary, [string]$copy.Primary)
    $UI.Secondary.Visibility = if ($copy.Secondary -and $Secondary) { 'Visible' } else { 'Collapsed' }
    $UI.Secondary.Content = [string]$copy.Secondary
    [Windows.Automation.AutomationProperties]::SetName($UI.Secondary, [string]$copy.Secondary)
    $UI.Buttons.Visibility = if ($UI.Primary.Visibility -eq 'Visible' -or $UI.Secondary.Visibility -eq 'Visible') { 'Visible' } else { 'Collapsed' }
    $opening = $Mode -eq 'open' -and $S.Mode -ne 'open'
    Set-GateMode $Mode
    if (-not $opening) {
        # A quiet cross-fade of the words between screens.
        $UI.CopyShift.BeginAnimation([Windows.Media.TranslateTransform]::YProperty, $null); $UI.CopyShift.Y = 0
        if ($motion) { $UI.Copy.BeginAnimation([Windows.UIElement]::OpacityProperty, (New-Animation 1 0.25 -From 0)) } else { $UI.Copy.BeginAnimation([Windows.UIElement]::OpacityProperty, $null); $UI.Copy.Opacity = 1 }
    }
    if ($UI.Primary.Visibility -eq 'Visible' -and $window.IsVisible) { [void]$UI.Primary.Focus() }
    Update-Dots
}

function Close-Setup {
    Stop-AllWork
    if ($headless) { $S.Finished = $true; return }
    $window.Close()
}

# ---------------------------------------------------------------- stars
# Static stars are drawn once into one image; a dozen separate stars twinkle.
function New-StarField {
    $group = New-Object Windows.Media.DrawingGroup
    $seed = [uint64]1337
    $random = { $script:starSeed = ($script:starSeed * 1664525 + 1013904223) % 4294967296; $script:starSeed / 4294967296.0 }
    $script:starSeed = $seed
    $colors = @{ white = (New-Brush '#FFFFFF'); warm = (New-Brush '#FFE7C4'); cool = (New-Brush '#C9E3FF') }
    $twinkle = @()
    for ($i = 0; $i -lt 190; $i++) {
        $x = (& $random) * 820; $y = (& $random) * 550
        $r = & $random; $size = if ($r -gt 0.975) { 2.2 } elseif ($r -gt 0.86) { 1.5 } else { 0.9 }
        $o = 0.15 + (& $random) * 0.6
        $t = & $random; $brush = if ($t -gt 0.86) { $colors.warm } elseif ($t -gt 0.66) { $colors.cool } else { $colors.white }
        if ($size -ge 1.5 -and $twinkle.Count -lt 12) { $twinkle += , @($x, $y, $size, $o, $brush); continue }
        $d = New-Object Windows.Media.GeometryDrawing($brush, $null, (New-Object Windows.Media.EllipseGeometry([Windows.Point]::new($x, $y), ($size / 2), ($size / 2))))
        $layer = New-Object Windows.Media.DrawingGroup; $layer.Opacity = $o; $layer.Children.Add($d); $group.Children.Add($layer)
    }
    # Five bright stars with a soft cross glint.
    foreach ($g in @(@(92, 132, 1), @(716, 96, 0.8), @(760, 380, 0.6), @(54, 430, 0.7), @(640, 250, 0.45))) {
        $len = 16 * $g[2]
        foreach ($horizontal in $true, $false) {
            $brush = New-Object Windows.Media.LinearGradientBrush
            $brush.StartPoint = '0,0'; $brush.EndPoint = $(if ($horizontal) { '1,0' } else { '0,1' })
            foreach ($stop in @(@('#00FFFFFF', 0), @('#DDFFFFFF', 0.5), @('#00FFFFFF', 1))) { $brush.GradientStops.Add((New-Object Windows.Media.GradientStop ([Windows.Media.ColorConverter]::ConvertFromString($stop[0])), $stop[1])) }
            $rect = if ($horizontal) { [Windows.Rect]::new(($g[0] - $len / 2), ($g[1] - 0.3), $len, 0.6) } else { [Windows.Rect]::new(($g[0] - 0.3), ($g[1] - $len / 2), 0.6, $len) }
            $group.Children.Add((New-Object Windows.Media.GeometryDrawing($brush, $null, (New-Object Windows.Media.RectangleGeometry($rect)))))
        }
        $group.Children.Add((New-Object Windows.Media.GeometryDrawing($colors.white, $null, (New-Object Windows.Media.EllipseGeometry([Windows.Point]::new($g[0], $g[1]), 1.5, 1.5)))))
    }
    # Pin the drawing to the scene's full size so it lines up with the canvas.
    $group.Children.Add((New-Object Windows.Media.GeometryDrawing($null, $null, (New-Object Windows.Media.RectangleGeometry([Windows.Rect]::new(0, 0, 820, 640))))))
    $group.Freeze()
    $UI.StarField.Source = New-Object Windows.Media.DrawingImage($group)
    $UI.TwinkleStars = @()
    foreach ($t in $twinkle) {
        $e = New-Object Windows.Shapes.Ellipse
        $e.Width = $t[2]; $e.Height = $t[2]; $e.Fill = $t[4]; $e.Opacity = $t[3]
        [Windows.Controls.Canvas]::SetLeft($e, $t[0] - $t[2] / 2); [Windows.Controls.Canvas]::SetTop($e, $t[1] - $t[2] / 2)
        [void]$UI.Twinkles.Children.Add($e)
        $UI.TwinkleStars += , @($e, $t[3])
    }
}
# Gentle twinkles (and, once the gate is open, a slow breath of its core) while the
# window is visible. Capped at 20 frames a second; stopped when hidden or minimised.
function Start-Ambience {
    if (-not $motion -or -not $window.IsVisible -or $window.WindowState -eq 'Minimized') { return }
    $board = New-Object Windows.Media.Animation.Storyboard
    [Windows.Media.Animation.Timeline]::SetDesiredFrameRate($board, 20)
    $i = 0
    foreach ($pair in $UI.TwinkleStars) {
        $a = New-Animation ([Math]::Max(0.05, $pair[1] * 0.25)) (1.6 + ($i % 5) * 0.55) -From $pair[1]
        $a.AutoReverse = $true; $a.RepeatBehavior = [Windows.Media.Animation.RepeatBehavior]::Forever
        $a.BeginTime = [TimeSpan]::FromSeconds(($i * 0.83) % 4.1)
        [Windows.Media.Animation.Storyboard]::SetTarget($a, $pair[0]); [Windows.Media.Animation.Storyboard]::SetTargetProperty($a, (New-Object Windows.PropertyPath('Opacity')))
        $board.Children.Add($a); $i++
    }
    $board.Begin($window, $true)
    $UI.Ambience = $board
}
function Stop-Ambience { if ($UI.Ambience) { $UI.Ambience.Stop($window); $UI.Ambience = $null } }

# ---------------------------------------------------------------- build the window
function New-GateWindow([string]$Title) {
    $xml = [xml][IO.File]::ReadAllText((Join-Path $PSScriptRoot 'Setup.xaml'), [Text.Encoding]::UTF8)
    $w = [Windows.Markup.XamlReader]::Load((New-Object Xml.XmlNodeReader $xml))
    foreach ($name in 'Fit', 'Scene', 'StarField', 'Twinkles', 'CoreGlow', 'GlowScale', 'GateCore', 'CoreScale', 'Gate', 'Shockwave', 'ShockScale', 'Dial', 'Ring', 'Percent', 'Limb',
        'Copy', 'CopyShift', 'Title', 'Line', 'Chips', 'Dots', 'Buttons', 'Primary', 'Secondary', 'Fine', 'Sheet', 'SheetTitle', 'SheetLine', 'SheetKeep', 'SheetStop', 'MinButton', 'CloseButton', 'Stream') {
        $UI[$name] = $w.FindName($name)
    }
    $w.Title = $Title
    [Windows.Automation.AutomationProperties]::SetName($w, $Title)
    foreach ($pair in @(@($UI.Gate, 'jump-gate.png', 1040), @($UI.GateCore, 'gate-core.png', 448))) {
        $bitmap = New-Object Windows.Media.Imaging.BitmapImage
        $bitmap.BeginInit(); $bitmap.UriSource = [Uri](Join-Path $P.Assets $pair[1]); $bitmap.DecodePixelWidth = $pair[2]; $bitmap.CacheOption = 'OnLoad'; $bitmap.EndInit(); $bitmap.Freeze()
        $pair[0].Source = $bitmap
    }
    # The dial: one animated value drives the ring, the number and the core's light.
    $UI.DialValue = New-Object Windows.Controls.ProgressBar
    $UI.DialValue.Minimum = 0; $UI.DialValue.Maximum = 1; $UI.DialValue.Value = 0
    $units = [Crucysian.Setup.RingOffset]::Units($UI.Ring)
    $UI.Ring.StrokeDashArray = New-Object Windows.Media.DoubleCollection (, [double[]]@($units, $units))
    $offset = New-Object Crucysian.Setup.RingOffset; $offset.Circumference = $units
    $binding = New-Object Windows.Data.Binding('Value'); $binding.Source = $UI.DialValue; $binding.Converter = $offset
    [void][Windows.Data.BindingOperations]::SetBinding($UI.Ring, [Windows.Shapes.Shape]::StrokeDashOffsetProperty, $binding)
    $binding = New-Object Windows.Data.Binding('Value'); $binding.Source = $UI.DialValue; $binding.Converter = New-Object Crucysian.Setup.PercentText
    [void][Windows.Data.BindingOperations]::SetBinding($UI.Percent, [Windows.Controls.TextBlock]::TextProperty, $binding)
    $UI.Ring.Visibility = 'Hidden'
    $UI.CoreFollow = New-Object Crucysian.Setup.Linear; $UI.CoreFollow.A = 0.06; $UI.CoreFollow.B = 0.22
    $UI.GlowFollow = New-Object Crucysian.Setup.Linear; $UI.GlowFollow.A = 0.12; $UI.GlowFollow.B = 0.25
    $UI.DotOn = New-Brush '#BFE3FF'; $UI.DotOff = New-Brush '#2EFFFFFF'
    $UI.DotList = @()
    for ($i = 0; $i -lt $StepList.Count; $i++) { $b = New-Object Windows.Controls.Border; $b.Width = 6; $b.Height = 6; $b.CornerRadius = 3; $b.Margin = '5,0'; $b.Background = $UI.DotOff; [void]$UI.Dots.Children.Add($b); $UI.DotList += $b }
    $UI.SheetTitle.Text = $T.stop.Title; $UI.SheetKeep.Content = $T.stop.Keep; $UI.SheetStop.Content = $T.stop.Stop
    $w
}
# Wires up what every window does. $OnEscape may close a card first: it then returns $true.
function Connect-GateWindow([scriptblock]$OnEscape = { $false }) {
    $scale = [Math]::Min(1.0, [Math]::Min(([Windows.SystemParameters]::WorkArea.Width - 40) / 820.0, ([Windows.SystemParameters]::WorkArea.Height - 40) / 640.0))
    $window.Width = 820 * $scale; $window.Height = 640 * $scale
    $UI.OnEscape = $OnEscape
    New-StarField
    $UI.Primary.Add_Click({ if ($S.Primary) { & $S.Primary } })
    $UI.Secondary.Add_Click({ if ($S.Secondary) { & $S.Secondary } })
    $UI.MinButton.Add_Click({ $window.WindowState = 'Minimized' })
    $UI.CloseButton.Add_Click({
        if ($S.Lanes.Count -gt 0 -and $S.Screen -notin 'allset', 'fix' -and -not $S.Repair) {
            $UI.SheetLine.Text = if ($S.Downloading) { $T.stop.Line + " We${Q}ll remove the unfinished download." } else { $T.stop.Line }
            $UI.Sheet.Visibility = 'Visible'; [void]$UI.SheetKeep.Focus()
        } else { $window.Close() }
    })
    $UI.SheetKeep.Add_Click({ $UI.Sheet.Visibility = 'Collapsed' })
    $UI.SheetStop.Add_Click({
        $downloading = $S.Downloading
        Stop-AllWork
        if ($downloading) { Remove-ClientDownload }
        $window.Close()
    })
    $window.Add_KeyDown({
        if ($_.Key -ne 'Escape') { return }
        if ($UI.Sheet.Visibility -eq 'Visible') { $UI.Sheet.Visibility = 'Collapsed'; return }
        if (& $UI.OnEscape) { return }
        $UI.CloseButton.RaiseEvent((New-Object Windows.RoutedEventArgs([Windows.Controls.Primitives.ButtonBase]::ClickEvent)))
    })
    $window.Add_MouseLeftButtonDown({ if ($_.ButtonState -eq 'Pressed' -and $_.OriginalSource -isnot [Windows.Controls.Button]) { try { $window.DragMove() } catch { } } })
    $window.Add_StateChanged({ if ($window.WindowState -eq 'Minimized') { Stop-Ambience } else { Start-Ambience } })
    $window.Add_IsVisibleChanged({ if ($window.IsVisible) { Start-Ambience } else { Stop-Ambience } })
    $window.Add_SourceInitialized({ [Crucysian.Setup.Native]::RoundCorners((New-Object Windows.Interop.WindowInteropHelper $window).Handle) })
}
# One window for each Windows user and folder: a second one brings the first forward.
function New-SingleInstance([string]$Name) {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value + '|' + $root.ToLowerInvariant()
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $suffix = ([BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($identity)))).Replace('-', '') } finally { $sha.Dispose() }
    $created = $false
    $mutex = New-Object Threading.Mutex($true, "Local\$Name-$suffix", [ref]$created)
    if (-not $created) {
        if (-not $headless) { [void][Crucysian.Setup.Native]::BringForward($WindowTitle) }
        $mutex.Dispose()
        exit 0
    }
    $mutex
}

# ---------------------------------------------------------------- render mode
# The window's scene in a frame of its own, to draw screens offscreen.
function New-RenderFrame {
    New-StarField
    $scene = $window.Content
    $window.Content = $null
    $frame = New-Object Windows.Controls.Grid
    $frame.Width = 900; $frame.Height = 720; $frame.Background = New-Brush '#262B31'
    $shadow = New-Object Windows.Controls.Border; $shadow.Margin = '40'; $shadow.CornerRadius = 8; $shadow.Background = New-Brush '#04060A'
    $effect = New-Object Windows.Media.Effects.DropShadowEffect; $effect.BlurRadius = 44; $effect.ShadowDepth = 12; $effect.Direction = 270; $effect.Opacity = 0.6; $shadow.Effect = $effect
    $holder = New-Object Windows.Controls.Border; $holder.Margin = '40'; $holder.Child = $scene
    $holder.Clip = New-Object Windows.Media.RectangleGeometry([Windows.Rect]::new(0, 0, 820, 640), 8, 8)
    [void]$frame.Children.Add($shadow); [void]$frame.Children.Add($holder)
    New-Item -ItemType Directory -Force -Path $RenderTo | Out-Null
    $frame
}
function Save-Frame([string]$Name) {
    foreach ($scale in 1, 2) {
        $frame.Measure([Windows.Size]::new(900, 720)); $frame.Arrange([Windows.Rect]::new(0, 0, 900, 720)); $frame.UpdateLayout()
        $done = New-Object Windows.Threading.DispatcherFrame
        [void][Windows.Threading.Dispatcher]::CurrentDispatcher.BeginInvoke([Windows.Threading.DispatcherPriority]::ApplicationIdle, [Action] { $done.Continue = $false })
        [Windows.Threading.Dispatcher]::PushFrame($done)
        $bitmap = [Windows.Media.Imaging.RenderTargetBitmap]::new([int](900 * $scale), [int](720 * $scale), [double](96 * $scale), [double](96 * $scale), [Windows.Media.PixelFormats]::Pbgra32)
        $bitmap.Render($frame)
        $encoder = New-Object Windows.Media.Imaging.PngBitmapEncoder; $encoder.Frames.Add([Windows.Media.Imaging.BitmapFrame]::Create($bitmap))
        $file = [IO.File]::Create((Join-Path $RenderTo ("final-{0}@{1}x.png" -f $Name, $scale))); try { $encoder.Save($file) } finally { $file.Dispose() }
    }
}
