# Host Setup only. The pilot manager owns the settings, calibration and key store.
# Keep the draft in this window until Your universe is saved. No calls in render mode.
$PilotSections = 'Population', 'Activities', 'Market', 'Combat', 'Paid'
$PilotActivities = 'mining', 'reprocessing', 'manufacturing', 'hauling', 'trading', 'training', 'ratting', 'security_missions', 'distribution_missions', 'salvage', 'looting', 'pvp'
$PilotCombat = 'piracy', 'ambushes', 'high_sec_raids', 'gate_camps', 'station_camps', 'attack_players'
$PilotMarket = 'buying', 'selling'
$PilotSwitches = $PilotActivities + $PilotCombat + $PilotMarket + @('fund_builders', 'expand_industry', 'pool_shipyards', 'always_online', 'clustered', 'high_sec', 'low_sec', 'null_sec', 'cooperation', 'corporations', 'alliances', 'local_chat', 'market_chat', 'ai')
# USD per million input and output tokens, standard API prices on 16 December 2026.
$PilotRates = @{
    'gpt-6-luna' = @(0.10, 0.50)
    'gpt-6.1-terra' = @(1, 5)
    'gpt-6.2-sol' = @(2, 10)
    'gpt-6.3-astra' = @(8, 40)
}

function Initialize-PilotControls($Window) {
    foreach ($name in 'UniversePage', 'UniverseChoices', 'PilotChoicePage', 'PilotOptions', 'PilotEnabled', 'PilotNote',
        'PilotChange', 'PilotSummary', 'PilotFit', 'PilotPage', 'PilotFine', 'PilotBack', 'PilotSave', 'PilotCancel',
        'PilotSky', 'PilotDormant', 'PilotFleet', 'PilotSwitchAura', 'PilotVega', 'PilotSirius') {
        $UI[$name] = $Window.FindName($name)
    }
    $UI.PilotDescription = $UI.PilotNote.Text
    $UI.PilotEnabled.Add_Checked({ Set-PilotChoice })
    $UI.PilotEnabled.Add_Unchecked({ Set-PilotChoice })
    # The native click follows the state change for both pointer and Space.
    # A settings load or programmatic restore never triggers this event.
    $UI.PilotEnabled.Add_Click({ Start-PilotReveal })
    $UI.PilotChoicePage.Add_IsVisibleChanged({ Update-PilotPresence })
    $UI.PilotChange.Add_Click({ Open-PilotPage })
    $UI.PilotBack.Add_Click({ Close-PilotChoice })
    $UI.PilotSave.Add_Click({ Save-Settings })
    $UI.PilotCancel.Add_Click({ Close-Settings })
}

function Test-PilotMotion {
    $motion -and $UI.PilotEnabled.IsChecked -and $UI.PilotChoicePage.IsVisible -and $window.WindowState -ne 'Minimized'
}
function Stop-PilotReveal {
    if (-not $S.PilotReveal) { return }
    # Sample the normal, settled frame immediately, even between two clicks
    # in the same dispatcher pass. Removing the clock alone takes a tick.
    $S.PilotReveal.SeekAlignedToLastTick($window, $S.PilotReveal.Duration.TimeSpan, [Windows.Media.Animation.TimeSeekOrigin]::BeginTime)
    $S.PilotReveal.Remove($window)
    $S.PilotReveal = $null
}
function Start-PilotReveal {
    if (-not (Test-PilotMotion)) { return }
    Stop-PilotReveal
    $S.PilotReveal = $UI.PilotChoicePage.FindResource('PilotIgnition')
    $S.PilotReveal.Begin($window, [Windows.Media.Animation.HandoffBehavior]::SnapshotAndReplace, $true)
    $S.PilotReveal.SeekAlignedToLastTick($window, [TimeSpan]::Zero, [Windows.Media.Animation.TimeSeekOrigin]::BeginTime)
}
function Update-PilotPresence {
    $active = Test-PilotMotion
    if (-not $active) { Stop-PilotReveal }
    if ($S.PilotTwinkle -eq $active) { return }
    if ($S.PilotTwinkle -and $UI.PilotEnabled.IsChecked -and -not $active) {
        Set-Switch $UI.PilotEnabled -Travel 62 -Now
    }
    $S.PilotTwinkle = $active
    foreach ($star in $UI.PilotVega, $UI.PilotSirius) {
        $star.BeginAnimation([Windows.UIElement]::OpacityProperty, $null)
        if (-not $active) { continue }
        $period = if ($star -eq $UI.PilotVega) { 1.88 } else { 2.71 }
        $twinkle = New-Animation 0.23 $period
        $twinkle.AutoReverse = $true
        $twinkle.RepeatBehavior = [Windows.Media.Animation.RepeatBehavior]::Forever
        [Windows.Media.Animation.Timeline]::SetDesiredFrameRate($twinkle, 15)
        $star.BeginAnimation([Windows.UIElement]::OpacityProperty, $twinkle)
    }
}

function Set-PilotChoice {
    if ($S.ApplyingPilots) { return }
    $S.PilotChoice = [bool]$UI.PilotEnabled.IsChecked
    if (-not $S.PilotChoice) {
        # A second opt-in must never silently re-enable paid calls, even
        # when the owner never opened the advanced settings.
        $S.PilotPaidOff = $true
        if ($S.PilotPageReady) { $UI.Pilots.ai.IsChecked = $false }
    }
    Update-PilotRow
}

function Format-PilotCount([int]$Count) {
    if ($Count -eq 1) { return '1 pilot' }
    '{0:N0} pilots' -f $Count
}

function Get-PilotLimit {
    if ($null -eq $S.PilotInfo.pilot_limit) { return 9999 }
    [int]$S.PilotInfo.pilot_limit
}

function Get-PilotSizing($Draft = (Get-PilotDraft)) {
    $info = $S.PilotInfo
    if (-not $info -or @($info.estimates).Count -ne 16) { return $info }
    $key = [int]$Draft.clustered
    if ($Draft.pvp -or $Draft.ratting -or $Draft.security_missions) { $key += 2 }
    if ($Draft.trading) { $key += 4 }
    if ($Draft.mining -or $Draft.hauling -or $Draft.distribution_missions -or $Draft.salvage -or $Draft.looting) { $key += 8 }
    # Compare the normalized values the manager will receive. Its current
    # recommendation may be memory-limited even when measured is false.
    $saved = $info.settings
    $same = $true
    foreach ($field in $PilotSwitches) {
        if ($Draft.$field -ne $saved.$field) { $same = $false; break }
    }
    if ($Draft.local_chat -and $Draft.chat_minutes -ne $saved.chat_minutes) { $same = $false }
    if ($Draft.ai -and ($Draft.ai_minutes -ne $saved.ai_minutes -or
        $Draft.daily_cents -ne $saved.daily_cents -or $Draft.model -ne $saved.model)) { $same = $false }
    $total = if ($same) { $info.recommended } else { $info.estimates[$key] }
    [pscustomobject]@{recommended=$total; measured=($same -and $info.measured); alternative=$info.estimates[($key -bxor 1)]}
}
function Update-PilotSizing {
    $sizing = Get-PilotSizing
    if (-not $sizing) { return }
    $number = Format-PilotCount $sizing.recommended
    $UI.PilotFit.Text = "$number recommended for this PC"
    if (-not $S.PilotPageReady) { return }
    $p = $UI.Pilots
    if ($p.Automatic.IsChecked -and $p['count'].Text -ne [string]$sizing.recommended) {
        $S.ApplyingPilots = $true
        try { $p['count'].Text = [string]$sizing.recommended } finally { $S.ApplyingPilots = $false }
    }
    $p.fund_builders.IsEnabled = $p.manufacturing.IsChecked -and $p.trading.IsChecked -and $p.buying.IsChecked -and $p.selling.IsChecked
    $p.pool_shipyards.IsEnabled = $p.fund_builders.IsEnabled -and $p.cooperation.IsChecked -and $p.corporations.IsChecked -and $p.hauling.IsChecked
    $p.expand_industry.IsEnabled = $p.fund_builders.IsEnabled -and $p.fund_builders.IsChecked
    $p.Capital.Text = if (-not $p.fund_builders.IsEnabled) {
        'Requires manufacturing, buying and selling.'
    } elseif (-not $p.fund_builders.IsChecked) {
        'Builders use their regular starting funds.'
    } elseif ($p['count'].Text -match '^[0-9]{1,4}$' -and [int]$p['count'].Text -gt 0) {
        $group = if ($p.expand_industry.IsChecked) { 10.0 } else { 32.0 }
        $builders = [Math]::Max(1, [int][Math]::Floor(([int]$p['count'].Text + $group / 2) / $group))
        $who = if ($builders -eq 1) { '1 builder' } else { "$builders builders" }
        "Up to $who funded to 500,000 ISK each. Once per account."
    } else { 'Enter a pilot count to see the allocation.' }
    $basis = if ($sizing.measured) { 'Sustained' } else { 'Estimated' }
    $p.Sizing.Text = if ($sizing.alternative) {
        $other = if ($p.clustered.IsChecked) { 'spread out' } else { 'grouped' }
        "$basis for this setup $([char]0x00b7) $number. About $(Format-PilotCount $sizing.alternative) $other."
    } else { "$basis for this setup $([char]0x00b7) $number. Fewer may be online under load." }
}

function Get-PilotSummary($Draft) {
    if ($UI.SwitchDev.IsChecked) { return 'Turn off Development mode to use bots.' }
    if ($S.PilotProblem) { return 'Other settings are still available.' }
    if ($S.PilotJob.Action -eq 'settings' -and -not $S.PilotInfo) { return 'Checking pilot settings...' }
    if (-not $S.PilotInfo) { return 'The pilot manager has not reported a capacity.' }
    $basis = if ((Get-PilotSizing $Draft).measured) { 'Measured capacity' } else { 'Estimated capacity' }
    $separator = '  ' + [char]0x00b7 + '  '
    $population = if ($Draft.count) { 'Manual count ' + (Format-PilotCount $Draft.count) }
        elseif ($Draft.always_online) { 'Adjusts as you play' } else { '16-hour shifts' }
    if (-not $Draft.enabled) { return "$basis$separator$population" }
    if (($S.PilotPageReady -and (Get-PilotProblem)) -or $Draft.count -gt (Get-PilotLimit) -or
        ($Draft.ai -and -not $S.PilotInfo.has_key -and -not $S.PilotPageReady)) { return "$basis$separator" + 'Check settings' }
    $cost = if ($Draft.ai) { 'AI cap {0}/day' -f (Format-PilotCost ($Draft.daily_cents / 100.0)) } else { 'Paid AI off' }
    $summary = @($basis, $population, $cost)
    if ($Draft.pvp -and -not $Draft.attack_players) { $summary += 'Bot PvP on' }
    $summary -join $separator
}

function Get-PilotWarning($Draft) {
    if ($UI.SwitchDev.IsChecked -or -not $Draft.pvp -or -not $Draft.attack_players) { return }
    if ($Draft.enabled) { return 'Bots can attack you and other players' }
    if (-not $S.PilotInfo.settings.enabled) { return 'If enabled, bots can attack you and other players' }
}

function Set-PilotSummary {
    $label = $UI.PilotSummary
    $draft = Get-PilotDraft
    $summary = Get-PilotSummary $draft
    $warning = Get-PilotWarning $draft
    if ($warning) { $summary += '  ' + [char]0x00b7 + '  ' + $warning }
    if ($label.Text -eq $summary) { return }
    # The switch's accessible status binds to the complete text, including the warning.
    $label.Text = $summary
    if ($warning) {
        $start = $label.Inlines.FirstInline.ContentStart.GetPositionAtOffset($summary.Length - $warning.Length)
        $span = [Windows.Documents.TextRange]::new($start, $label.ContentEnd)
        $span.ApplyPropertyValue([Windows.Documents.TextElement]::ForegroundProperty, (New-Brush '#FFD39C'))
        $span.ApplyPropertyValue([Windows.Documents.TextElement]::FontWeightProperty, [Windows.FontWeights]::SemiBold)
    }
}

function Update-PilotRow([switch]$Now) {
    $room = (Get-PilotLimit) -gt 0
    $available = $null -ne $S.PilotInfo -and -not $UI.SwitchDev.IsChecked -and $room
    # When enabling development mode, first find out whether we must also
    # disable an existing population. A missing manager leaves Setup usable.
    if (-not $S.SettingsBusy) {
        $UI.PilotSave.IsEnabled = -not ($S.PilotJob.Action -eq 'settings' -and -not $S.PilotInfo -and
            $UI.SwitchDev.IsChecked -and -not $S.Settings.dev_mode)
    }
    $S.ApplyingPilots = $true
    try { $UI.PilotEnabled.IsChecked = $available -and $S.PilotChoice } finally { $S.ApplyingPilots = $false }
    $UI.PilotEnabled.IsEnabled = $available
    # Reserve the button's slot so the switch stays under the pointer.
    $UI.PilotChange.Visibility = if ($UI.PilotEnabled.IsChecked) { 'Visible' } else { 'Hidden' }
    Stop-PilotReveal
    $lit = [bool]$UI.PilotEnabled.IsChecked
    $UI.PilotDormant.Opacity = if ($lit) { 0 } else { .54 }
    foreach ($layer in $UI.PilotSky, $UI.PilotFleet, $UI.PilotSwitchAura) { $layer.Opacity = [double]$lit }
    $UI.PilotFit.Text = if (-not $room) { 'One connection reserved for you' }
        elseif ($S.PilotInfo) { (Format-PilotCount (Get-PilotSizing).recommended) + ' recommended for this PC' }
        elseif ($S.PilotJob) { 'Checking this PC...' } else { 'Capacity unavailable' }
    Set-PilotSummary
    $UI.PilotNote.Text = if ($UI.SwitchDev.IsChecked) {
        'Bots cannot play as game masters. Development mode gives everyone that role.'
    } elseif (-not $room) {
        'Allow at least two server sessions to enable player bots.'
    } elseif ($S.PilotInfo.needs_approval -and $UI.PilotEnabled.IsChecked) {
        'The pilot manager changed. Choose {0} to approve this version.' -f $UI.PilotSave.Content
    } elseif (-not $lit -and ($S.PilotPageReady -or $S.PilotInfo.settings.enabled)) {
        if (Test-UnfinishedPilotDraft) { 'Edits will be discarded. Your previous settings will be kept with bots and paid AI off.' }
        else { 'Saving keeps your settings for next time. Bots and paid AI will be off.' }
    } elseif ($S.PilotProblem) { $S.PilotProblem } else { $UI.PilotDescription }
    # Preserve the live capacity binding when the options page updates it.
    $help = $UI.PilotFit.Text
    if (-not $lit) { $help += '. ' + $UI.PilotNote.Text }
    $UI.PilotEnabled.SetCurrentValue([Windows.Automation.AutomationProperties]::HelpTextProperty, $help)
    if ($S.PilotInfo.running -and -not $S.SettingsBusy -and -not $S.PilotProblem) {
        $UI.PilotFine.Text = if ($lit) { 'Changing bot settings signs the pilots out. Restart the server to bring them back.' }
            else { 'The pilots will sign out when you save.' }
    }
    Set-Switch $UI.PilotEnabled -Travel 62 -Now:($Now -or $UI.PilotChoicePage.Visibility -ne 'Visible')
    Update-PilotPresence
}

function New-PilotPage {
    $markup = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'Pilots.xaml'), [Text.Encoding]::UTF8)
    $page = [Windows.Markup.XamlReader]::Parse($markup)
    [void]$UI.PilotPage.Children.Add($page)
    $controls = @{}
    foreach ($name in ($PilotSwitches + @('Status', 'GoBack', 'Hint', 'Automatic', 'Manual', 'count', 'Hardware', 'Sizing','Capital',
        'chat_minutes', 'ai_minutes', 'Budget', 'Models', 'KeyLabel', 'ApiKey', 'RemoveKey', 'MarketGuide', 'Estimate', 'Uncapped', 'Rate'))) {
        $controls[$name] = $page.FindName($name)
    }
    foreach ($name in $PilotSections) {
        $controls[$name] = $page.FindName($name)
        $tab = $page.FindName($name + 'Tab')
        $controls[$name + 'Tab'] = $tab
        $tab.Add_Checked({ Show-PilotSection })
    }
    $UI.Pilots = $controls
    $controls.GoBack.Add_Click({ Close-PilotPage })
    foreach ($name in $PilotSwitches) {
        $controls[$name].Add_Checked({ param($sender) Update-PilotFields $sender })
        $controls[$name].Add_Unchecked({ param($sender) Update-PilotFields $sender })
    }
    $controls.Automatic.Add_Checked({
        if ($S.ApplyingPilots) { return }
        $S.PilotManualCount = $UI.Pilots['count'].Text
        Update-PilotFields
    })
    $controls.Manual.Add_Checked({
        if ($S.ApplyingPilots) { return }
        if ($null -ne $S.PilotManualCount) { $UI.Pilots['count'].Text = $S.PilotManualCount }
        Update-PilotFields
    })
    foreach ($radio in $controls.Models.Children) {
        $radio.Add_Checked({ Update-PilotFields })
    }
    foreach ($name in 'count', 'chat_minutes', 'ai_minutes', 'Budget') {
        $controls[$name].Add_TextChanged({ Update-PilotFields })
    }
    $controls.ApiKey.Add_PasswordChanged({ Update-PilotFields })
    $controls.RemoveKey.Add_Checked({ Update-PilotFields })
    $controls.RemoveKey.Add_Unchecked({ Update-PilotFields })
}

function Initialize-PilotPage {
    if (-not $UI.Pilots) { New-PilotPage }
    $controls = $UI.Pilots
    $info = $S.PilotInfo
    $draft = $info.settings
    $S.ApplyingPilots = $true
    try {
        foreach ($name in $PilotSwitches) {
            $controls[$name].IsChecked = [bool]$draft.$name
            if ($name -eq 'ai' -and (-not $draft.enabled -or $S.PilotPaidOff)) { $controls.ai.IsChecked = $false }
            Set-Switch $controls[$name] -Now
        }
        $S.PilotCombatChoice = @{}
        $controls.Status.Text = if ($info.running) { '{0} online' -f $info.online } else { 'Manager stopped' }
        $S.PilotManualCount = if ($draft.count) { [string]$draft.count }
        $controls.Automatic.IsChecked = $draft.count -eq 0
        $controls.Manual.IsChecked = $draft.count -gt 0
        $controls['count'].Text = if ($draft.count) { [string]$draft.count } else { [string]$info.recommended }
        $controls.Hardware.Text = [string]$info.hardware
        $controls.Hardware.ToolTip = [string]$info.hardware
        $controls.chat_minutes.Text = [string]$draft.chat_minutes
        $controls.ai_minutes.Text = [string]$draft.ai_minutes
        $controls.Budget.Text = ($draft.daily_cents / 100.0).ToString('0.00', [Globalization.CultureInfo]::InvariantCulture)
        foreach ($model in $controls.Models.Children) { $model.IsChecked = $model.Tag -eq $draft.model }
        $controls.KeyLabel.Text = if ($info.has_key) { 'API key saved. Enter a new one to replace it.' } else { 'API key' }
        $controls.RemoveKey.Visibility = if ($info.has_key) { 'Visible' } else { 'Collapsed' }
        $controls.RemoveKey.IsChecked = $false
        $controls.PopulationTab.IsChecked = $true
    } finally { $S.ApplyingPilots = $false }
    $S.PilotPageReady = $true
    Show-PilotSection
    Update-PilotFields
}

function Show-PilotSection {
    foreach ($section in $PilotSections) {
        $UI.Pilots[$section].Visibility = if ($UI.Pilots[$section + 'Tab'].IsChecked) { 'Visible' } else { 'Collapsed' }
    }
}

# A short native transition. The hidden page keeps its controls and draft, but
# cannot take a keyboard command or a mouse click behind the current page.
function Switch-PilotPage([string]$Page, [bool]$Forward, $Focus) {
    if ($S.SettingsBusy) { return }
    $UI.SettingsSave.IsDefault = $Page -eq 'UniversePage'
    $UI.PilotSave.IsDefault = $Page -eq 'PilotChoicePage'
    if ($UI.Pilots) { $UI.Pilots.GoBack.IsDefault = $Page -eq 'PilotPage' }
    $incoming = $UI[$Page]
    $outgoing = $UI[$S.SettingsPage]
    $S.SettingsPage = $Page
    $outgoing.Visibility = 'Hidden'
    $incoming.Visibility = 'Visible'
    Update-PilotPresence
    if ($motion) {
        $start = if ($Forward) { 48 } else { -48 }
        $incoming.RenderTransform.BeginAnimation([Windows.Media.TranslateTransform]::XProperty, (New-Animation 0 0.23 -From $start -Ease))
        $incoming.BeginAnimation([Windows.UIElement]::OpacityProperty, (New-Animation 1 0.20 -From 0 -Ease))
    }
    if ($window.IsVisible) { [void]$Focus.Focus() }
}
function Open-PilotChoice {
    Update-PilotRow -Now
    Switch-PilotPage 'PilotChoicePage' $true $UI.PilotSave
}
function Close-PilotChoice {
    Switch-PilotPage 'UniversePage' $false $UI.SettingsSave
}
function Open-PilotPage([string]$Focus = 'GoBack') {
    if (-not $UI.PilotEnabled.IsChecked -or $S.SettingsBusy) { return }
    if (-not $S.PilotPageReady) { Initialize-PilotPage }
    Update-PilotMarketGuide
    Switch-PilotPage 'PilotPage' $true $UI.Pilots[$Focus]
}
function Close-PilotPage {
    Set-PilotSummary
    Switch-PilotPage 'PilotChoicePage' $false $UI.PilotChange
}

function Get-PilotModel {
    foreach ($radio in $UI.Pilots.Models.Children) { if ($radio.IsChecked) { return [string]$radio.Tag } }
}
function Get-PilotBudget {
    $value = $UI.Pilots.Budget.Text.Trim().Replace(',', '.')
    if ($value -notmatch '^[0-9]{1,4}(\.[0-9]{1,2})?$') { return }
    $cents = [decimal]::Parse($value, [Globalization.CultureInfo]::InvariantCulture) * 100
    if ($cents -le 100000) { return [int]$cents }
}
function Format-PilotCost([double]$Dollars) {
    if ($Dollars -gt 0 -and $Dollars -lt 0.01) { return '<$0.01' }
    '$' + $Dollars.ToString('N2', [Globalization.CultureInfo]::InvariantCulture)
}
function Test-PilotMinutes([string]$Text) {
    $Text -match '^[0-9]{1,4}$' -and [int]$Text -ge 1 -and [int]$Text -le 1440
}
function Get-PilotMinimum {
    $model = Get-PilotModel
    $rates = $PilotRates[$model]
    $limit = if ($model -in 'gpt-6-luna','gpt-6.1-terra') { 128 } else { 1024 }
    # A request can include cache writes at 125% of the ordinary input rate.
    [int][Math]::Ceiling((2048 * $rates[0] * 1.25 + $limit * $rates[1]) / 10000.0)
}
function Update-PilotEstimate {
    $controls = $UI.Pilots
    $model = Get-PilotModel
    $rates = $PilotRates[$model]
    $outputTokens = if ($model -in 'gpt-6-luna','gpt-6.1-terra') { 100 } else { 350 }
    $controls.Rate.Text = 'Assumes 500 input and {0} output tokens per call at {1} and {2} per million.' -f $outputTokens, (Format-PilotCost $rates[0]), (Format-PilotCost $rates[1])
    $controls.Uncapped.Text = ''
    # Update-PilotSizing has already put the recommended or manual count here.
    $count = $controls['count'].Text
    $interval = $controls.ai_minutes.Text
    $budget = Get-PilotBudget
    if ($count -notmatch '^[0-9]{1,4}$' -or [int]$count -lt 1 -or [int]$count -gt (Get-PilotLimit) -or -not (Test-PilotMinutes $interval)) {
        $controls.Estimate.Text = 'Check pilot count and call interval.'
        return
    }
    $hours = if ($controls.always_online.IsChecked) { 24 } else { 16 }
    $calls = [int]$count * [Math]::Ceiling($hours * 60.0 / [int]$interval)
    $cost = $calls * (500 * $rates[0] + $outputTokens * $rates[1]) / 1000000.0
    $controls.Estimate.Text = if (-not $controls.ai.IsChecked) { 'Paid AI is off' }
        elseif (-not $budget) { 'Set a daily limit' }
        elseif ($budget -lt (Get-PilotMinimum)) { 'Limit below one call' }
        elseif ($cost -gt $budget / 100.0) { 'Capped at {0} per day' -f (Format-PilotCost ($budget / 100.0)) }
        else { 'About {0} per day' -f (Format-PilotCost $cost) }
    $controls.Uncapped.Text = '{0}/day before limits for {1} at {2} hours each, up to {3:N0} calls.' -f (Format-PilotCost $cost), (Format-PilotCount $count), $hours, $calls
}

function Test-NewPilotKey {
    $secure = $UI.Pilots.ApiKey.SecurePassword
    try { return $secure.Length -gt 0 } finally { $secure.Dispose() }
}
function Get-PilotProblem { (Get-PilotIssue).Message }
function Get-PilotIssue {
    $controls = $UI.Pilots
    $limit = Get-PilotLimit
    if ($limit -lt 1) {
        return @{Tab='PopulationTab'; Field='Automatic'; Message='Allow at least two server sessions to enable player bots.'}
    }
    if ($controls.Manual.IsChecked -and ($controls['count'].Text -notmatch '^[0-9]{1,4}$' -or [int]$controls['count'].Text -lt 1 -or [int]$controls['count'].Text -gt $limit)) {
        $message = if ($limit -eq 1) { 'Choose Automatic or 1 pilot to leave a connection for you.' }
            else { 'In Population, choose Automatic or enter 1 to {0:N0} pilots.' -f $limit }
        return @{Tab='PopulationTab'; Field='count'; Message=$message}
    }
    if (-not ($controls.high_sec.IsChecked -or $controls.low_sec.IsChecked -or $controls.null_sec.IsChecked)) {
        return @{Tab='PopulationTab'; Field='high_sec'; Message='In Population, choose at least one security level.'}
    }
    if (-not ($PilotActivities | Where-Object { $controls[$_].IsChecked })) {
        return @{Tab='ActivitiesTab'; Field='mining'; Message='Choose an activity such as mining, skill training or PvP.'}
    }
    if ($controls.trading.IsChecked -and -not ($controls.buying.IsChecked -or $controls.selling.IsChecked)) {
        return @{Tab='MarketTab'; Field='buying'; Message='In Market & groups, choose Buying or Selling, or turn off Use the market.'}
    }
    if ($controls.local_chat.IsChecked -and -not (Test-PilotMinutes $controls.chat_minutes.Text)) {
        return @{Tab='CombatTab'; Field='chat_minutes'; Message='In Combat & Local, set a quiet period of 1 to 1,440 minutes.'}
    }
    if ($controls.ai.IsChecked -and $UI.PilotEnabled.IsChecked) {
        if (-not (Test-PilotMinutes $controls.ai_minutes.Text)) {
            return @{Tab='PaidTab'; Field='ai_minutes'; Message='In Paid AI, set 1 to 1,440 minutes between calls.'}
        }
        $budget = Get-PilotBudget
        if (-not $budget) {
            return @{Tab='PaidTab'; Field='Budget'; Message='In Paid AI, set a daily limit of $0.01 to $1,000.00.'}
        }
        $minimum = Get-PilotMinimum
        if ($budget -lt $minimum) {
            $message = 'In Paid AI, set a daily limit of at least {0} for this model.' -f (Format-PilotCost ($minimum / 100.0))
            return @{Tab='PaidTab'; Field='Budget'; Message=$message}
        }
        if (-not (Test-NewPilotKey) -and (-not $S.PilotInfo.has_key -or $controls.RemoveKey.IsChecked)) {
            $field = if ($controls.RemoveKey.IsChecked) { 'RemoveKey' } else { 'ApiKey' }
            return @{Tab='PaidTab'; Field=$field; Message='Enter an API key in Paid AI or switch off paid AI.'}
        }
    }
}
function Update-PilotMarketGuide {
    $p = $UI.Pilots
    $p.MarketGuide.Text = if (-not $p.trading.IsChecked) {
        'Buying and selling are off. Your choices below are saved.'
    } elseif ($UI.MarketEveryItem.IsChecked) {
        'Every-item seed supplies ships and buys minerals at market stations.'
    } else {
        'NPC seed relies on players for frigates and mineral bids. Every-item seed supplies both.'
    }
}
function Update-PilotFields($Box = $null) {
    if ($S.ApplyingPilots -or -not $S.PilotPageReady) { return }
    $controls = $UI.Pilots
    if ($Box) { Set-Switch $Box }
    if ($Box -eq $controls.ai -and -not $controls.ai.IsChecked) {
        # Never carry a replacement key into a later opt-in.
        $controls.ApiKey.Clear()
    }
    Update-PilotMarketGuide
    $controls['count'].IsEnabled = $controls.Manual.IsChecked
    $controls.chat_minutes.IsEnabled = $controls.local_chat.IsChecked
    $controls.market_chat.IsEnabled = $controls.local_chat.IsChecked -and $controls.trading.IsChecked
    # Switching off all market use suspends both directions but keeps the
    # owner's separate buying and selling choices for the next time.
    foreach ($name in $PilotMarket) { $controls[$name].IsEnabled = $controls.trading.IsChecked }
    if ($Box -eq $controls.pvp) {
        $S.ApplyingPilots = $true
        try {
            foreach ($name in $PilotCombat) {
                if (-not $controls.pvp.IsChecked) { $S.PilotCombatChoice[$name] = $controls[$name].IsChecked }
                $controls[$name].IsChecked = $controls.pvp.IsChecked -and $S.PilotCombatChoice[$name]
                Set-Switch $controls[$name]
            }
        } finally { $S.ApplyingPilots = $false }
    }
    foreach ($name in $PilotCombat) { $controls[$name].IsEnabled = $controls.pvp.IsChecked }
    $controls.ApiKey.IsEnabled = $controls.ai.IsChecked -and -not $controls.RemoveKey.IsChecked
    $controls.RemoveKey.IsEnabled = -not (Test-NewPilotKey)
    Update-PilotSizing
    Update-PilotEstimate
    [Windows.Automation.AutomationProperties]::SetHelpText($controls.Automatic, $controls.Sizing.Text)
    [Windows.Automation.AutomationProperties]::SetHelpText($controls['count'], $controls.Sizing.Text)
    [Windows.Automation.AutomationProperties]::SetHelpText($controls.ai_minutes, $controls.Uncapped.Text)
    [Windows.Automation.AutomationProperties]::SetHelpText($controls.Budget, $controls.Estimate.Text)
    # Read the actionable message with the field focused by a rejected save.
    $issue = Get-PilotIssue
    $problem = $issue.Message
    if ($S.PilotErrorField -and $S.PilotErrorField -ne $issue.Field) {
        [Windows.Automation.AutomationProperties]::SetItemStatus($controls[$S.PilotErrorField], '')
    }
    $S.PilotErrorField = $issue.Field
    if ($issue) { [Windows.Automation.AutomationProperties]::SetItemStatus($controls[$issue.Field], $problem) }
    $controls.Hint.Foreground = if ($problem) { New-Brush '#FFCB95' } else { New-Brush '#A2B3C6' }
    $controls.Hint.Text = if ($problem) { $problem } else { 'Go back to review and save your choices.' }
}

# Only the protected bytes leave the window. Do not create a managed string of
# the password, use a command-line argument, or pass it through the setup log.
function Protect-PilotKey {
    Add-Type -AssemblyName System.Security
    $secure = $UI.Pilots.ApiKey.SecurePassword
    $pointer = [IntPtr]::Zero
    $chars = $null
    $bytes = $null
    try {
        $pointer = [Runtime.InteropServices.Marshal]::SecureStringToGlobalAllocUnicode($secure)
        $chars = New-Object char[] $secure.Length
        [Runtime.InteropServices.Marshal]::Copy($pointer, $chars, 0, $chars.Length)
        $bytes = [Text.Encoding]::UTF8.GetBytes($chars)
        $blob = [Security.Cryptography.ProtectedData]::Protect($bytes, $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
        return [Convert]::ToBase64String($blob)
    } finally {
        if ($bytes) { [Array]::Clear($bytes, 0, $bytes.Length) }
        if ($chars) { [Array]::Clear($chars, 0, $chars.Length) }
        if ($pointer -ne [IntPtr]::Zero) { [Runtime.InteropServices.Marshal]::ZeroFreeGlobalAllocUnicode($pointer) }
        $secure.Dispose()
    }
}

function Test-UnfinishedPilotDraft {
    $S.PilotPageReady -and -not $UI.PilotEnabled.IsChecked -and (Get-PilotProblem)
}
function Get-PilotDraft {
    if (-not $S.PilotInfo) { return }
    $draft = $S.PilotInfo.settings.PSObject.Copy()
    $draft.enabled = [bool]$UI.PilotEnabled.IsChecked
    # Turning the population off is always possible. A complete draft can
    # be saved for next time. An invalid one leaves the saved profile intact.
    if (-not $S.PilotPageReady -or (Test-UnfinishedPilotDraft)) {
        if (-not $draft.enabled -or -not $S.PilotInfo.settings.enabled -or $S.PilotPaidOff) { $draft.ai = $false }
        return $draft
    }
    $controls = $UI.Pilots
    foreach ($name in $PilotSwitches) { $draft.$name = [bool]$controls[$name].IsChecked }
    if (-not $draft.enabled) { $draft.ai = $false }
    if (-not $draft.pvp) { foreach ($name in $PilotCombat) { $draft.$name = $false } }
    if ($controls.Automatic.IsChecked) { $draft.count = 0 }
    elseif ($controls['count'].Text -match '^[0-9]{1,4}$') { $draft.count = [int]$controls['count'].Text }
    if (Test-PilotMinutes $controls.chat_minutes.Text) { $draft.chat_minutes = [int]$controls.chat_minutes.Text }
    $draft.model = Get-PilotModel
    if (Test-PilotMinutes $controls.ai_minutes.Text) { $draft.ai_minutes = [int]$controls.ai_minutes.Text }
    $budget = Get-PilotBudget
    if ($null -ne $budget) { $draft.daily_cents = $budget }
    $draft
}

# Validate before either program writes. Keep only a protected request while
# the builder saves the ordinary settings, and skip the manager for no change.
function Confirm-PilotDraft {
    $S.PilotRequest = $null
    if (-not $S.PilotInfo) { return $true }
    if ($UI.PilotEnabled.IsChecked) {
        if (-not $S.PilotPageReady -and (($S.PilotInfo.settings.ai -and -not $S.PilotInfo.has_key) -or
            [int]$S.PilotInfo.settings.count -gt (Get-PilotLimit))) { Initialize-PilotPage }
        if ($S.PilotPageReady) {
            $issue = Get-PilotIssue
            if ($issue) {
                $UI.Pilots[$issue.Tab].IsChecked = $true
                Open-PilotPage -Focus $issue.Field
                return $false
            }
        }
    }
    $draft = Get-PilotDraft
    $remove = $S.PilotPageReady -and $UI.Pilots.RemoveKey.IsChecked
    $key = $null
    if ($draft.ai -and $S.PilotPageReady -and (Test-NewPilotKey)) {
        try { $key = Protect-PilotKey }
        catch { Set-SettingsFine 'Windows could not protect the API key. Try again or switch off paid AI.'; return $false }
    }
    if ($key -or $remove -or ($draft.enabled -and $S.PilotInfo.needs_approval) -or
        ($draft | ConvertTo-Json -Compress) -cne ($S.PilotInfo.settings | ConvertTo-Json -Compress)) {
        $S.PilotRequest = @{ settings = $draft; protected_key = $key; remove_key = $remove }
    }
    return $true
}

# Run the manager directly. Setup's ordinary child-process helper records both
# output streams. Here the streams are drained asynchronously and never logged.
function Stop-PilotJob {
    $job = $S.PilotJob
    if (-not $job) { return }
    $S.PilotJob = $null
    try { if (-not $job.Process.HasExited) { $job.Process.Kill() } } catch { }
    $job.Process.Dispose()
}
function Set-PilotFailure([string]$Action) {
    if ($Action -eq 'settings') {
        $S.PilotProblem = 'Could not open your bot settings. Reopen Setup to try again.'
        Update-PilotRow -Now
    } else {
        Set-SettingsBusy $false
        Set-SettingsFine 'Other settings saved. Could not confirm the bot settings. Check them and try again.'
    }
}
function Start-PilotJob([ValidateSet('settings', 'configure')][string]$Action) {
    $process = New-Object Diagnostics.Process
    $job = @{ Process = $process; Action = $Action; Clock = [Diagnostics.Stopwatch]::StartNew() }
    $S.PilotJob = $job
    try {
        $start = $process.StartInfo
        $start.FileName = $P.Pilots
        $start.WorkingDirectory = $root
        $start.Arguments = $Action
        $start.UseShellExecute = $false
        $start.CreateNoWindow = $true
        $start.RedirectStandardOutput = $true
        $start.RedirectStandardError = $true
        $start.StandardOutputEncoding = [Text.Encoding]::UTF8
        $start.RedirectStandardInput = $Action -eq 'configure'
        [void]$process.Start()
        $job.Output = $process.StandardOutput.ReadToEndAsync()
        $job.Errors = $process.StandardError.ReadToEndAsync()
        if ($start.RedirectStandardInput) {
            $json = $S.PilotRequest | ConvertTo-Json -Depth 4 -Compress
            $payload = [Text.Encoding]::UTF8.GetBytes($json)
            $job.Input = $process.StandardInput.BaseStream
            $job.Write = $job.Input.WriteAsync($payload, 0, $payload.Length)
        }
        $UI.SettingsTimer.Start()
    } catch {
        Stop-PilotJob
        Set-PilotFailure $Action
    } finally { $S.PilotRequest = $null }
}
function Set-PilotInfo($Info) {
    $settings = $Info.settings
    if ($settings.version -ne 1 -or -not $PilotRates.ContainsKey($settings.model) -or $Info.has_key -isnot [bool]) {
        throw 'Unsupported pilot settings.'
    }
    foreach ($name in ($PilotSwitches + 'enabled')) {
        if ($settings.$name -isnot [bool]) { throw 'Incomplete pilot settings.' }
    }
    if (($null -ne $Info.pilot_limit -and $Info.pilot_limit -notmatch '^[0-9]{1,4}$') -or
        $settings.count -notmatch '^[0-9]{1,4}$' -or $Info.recommended -notmatch '^[0-9]{1,4}$' -or
        -not (Test-PilotMinutes $settings.chat_minutes) -or -not (Test-PilotMinutes $settings.ai_minutes) -or
        $settings.daily_cents -notmatch '^[0-9]{1,6}$' -or [int]$settings.daily_cents -gt 100000) {
        throw 'Invalid pilot settings.'
    }
    $S.PilotInfo = $Info
    $S.PilotChoice = $settings.enabled
    $S.PilotProblem = $null
    Update-PilotRow -Now
}
function Update-PilotJob {
    $job = $S.PilotJob
    if (-not $job) { return }
    try {
        if ($job.Clock.Elapsed.TotalSeconds -gt 20) { throw 'Pilot manager timeout.' }
        if ($job.Write) {
            if (-not $job.Write.IsCompleted) { return }
            [void]$job.Write.GetAwaiter().GetResult()
            $job.Input.Close()
            $job.Write = $null
        }
        if (-not ($job.Process.HasExited -and $job.Output.IsCompleted -and $job.Errors.IsCompleted)) { return }
        if ($job.Process.ExitCode -ne 0) { throw 'Pilot manager unavailable.' }
        $info = $job.Output.GetAwaiter().GetResult() | ConvertFrom-Json
        Set-PilotInfo $info
    } catch {
        Stop-PilotJob
        Set-PilotFailure $job.Action
        return
    }
    Stop-PilotJob
    if ($job.Action -eq 'configure') {
        Set-SettingsBusy $false
        Close-Settings -Saved
    }
}
function Clear-PilotDraft {
    Stop-PilotJob
    $S.PilotRequest = $null
    $S.PilotInfo = $null
    $S.PilotChoice = $false
    $S.PilotPaidOff = $false
    $S.PilotPageReady = $false
    $S.SettingsPage = 'UniversePage'
    $UI.PilotSave.IsDefault = $false
    $UI.PilotChoicePage.Visibility = 'Collapsed'
    Update-PilotPresence
    if ($UI.Pilots) {
        $UI.Pilots.GoBack.IsDefault = $false
        $UI.Pilots.ApiKey.Clear()
    }
    $UI.PilotPage.Visibility = 'Collapsed'
    $UI.UniversePage.Visibility = 'Visible'
}
function Start-PilotRead {
    Clear-PilotDraft
    $S.PilotProblem = $null
    if ($RenderTo) { return }
    if ((Test-Path -LiteralPath $P.Pilots -PathType Leaf) -and (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'Pilots.xaml') -PathType Leaf)) {
        Start-PilotJob 'settings'
    }
    else { $S.PilotProblem = 'The pilot manager is missing from this installation.' }
}
