"""One shop issue, then a tour of the tools that keep multiple runs moving."""
from math import cos, pi, sin, tau

import cairo

from .art import (AQUA, EDGE, INK, IRIS, LIME, MUTED, PANEL, PEACH, WHITE,
                  ease, emblem, gradient, route)


def cover(d, t, end=False):
    emblem(d, t)
    d.text(116, 185, 'F O R G E J O    /    G I T H U B    /    G I T L A B', 29, LIME, True)
    d.text(108, 415, 'forge-bot', 177, WHITE, True)
    if end:
        d.text(116, 614, 'Start with one issue.', 76, LIME, True)
        d.text(116, 741, 'github.com/AgentaaU/forge-bot', 43, WHITE, mono=True)
    else:
        d.text(116, 628, 'Coding agents for your', 68, MUTED)
        d.text(116, 716, 'issues and pull requests.', 68, LIME, True)


def caption(d, title, subtitle, *lines, accent=LIME):
    d.text(105, 335, title, 92, WHITE, True)
    d.text(105, 437, subtitle, 92, accent, True)
    for i, line in enumerate(lines):
        d.text(110, 600 + i * 59, line, 44, MUTED)


def message(d, y, author, color, words, t, x=920, width=875):
    if t < 0:
        return
    y += 25 * (1 - ease(t, 0, .4))
    d.panel(x, y, width, 196)
    d.dot(x + 72, y + 61, 32, color)
    d.text(x + 72, y + 61, author[0], 36, INK, True, align='center')
    d.text(x + 125, y + 61, author, 36, color, True)
    d.type(x + 44, y + 136, words, t - .3, 1.25, 38, WHITE)


def issue(d, t):
    caption(d, 'Start in', 'the issue.', 'Orders ship free at $50.',
            'Why does checkout still', 'charge $5 for shipping?')
    d.panel(916, 198, 877, 412, 'F4F9F2')
    d.text(976, 267, 'acme/shop   /   Issue #42', 35, '386359', mono=True)
    d.text(976, 354, 'Free shipping fails at $50', 56, INK, True)
    for i, (item, value) in enumerate([('Subtotal', '$50.00'), ('Shipping', '+ $5.00')]):
        y = 457 + i * 83
        if i:
            d.rect(958, y - 36, 792 * ease(t, .8, .75), 74, 'FFDAD1', 15)
        d.text(978, y, item, 42, INK)
        d.text(1720, y, value, 43, INK, True, True, 'right')
    message(d, 660, 'You', LIME, '@agent Fix the shipping rule.', t - 2)


def gateway(d, t):
    d.text(105, 235, 'How a comment reaches your agent', 84, WHITE, True)
    for i, x in enumerate((344, 960, 1576)):
        if i < 2:
            d.wire(route(x, 518, x + 616, 518), ease(t, .7 + 2.65 * i, 1.4), AQUA, 5)
        on = t >= (0, 1.95, 4.6)[i]
        color = (IRIS, AQUA, LIME)[i]
        d.glow(x, 518, 235, color, .21 if on else .04)
        d.rect(x - 102, 416, 204, 204, color if on else PANEL, 60)
        d.text(x, 513, ('@', 'f.', '>_')[i], 100, INK if on else MUTED, True, True, 'center')
        d.text(x, 706, ('Your forge', 'Gateway', 'Coding agent')[i], 52, WHITE, True, align='center')
        for j, line in enumerate([('Signed webhook', 'or polling'),
                                  ('Verify the signature', 'Check user and repo'),
                                  ('Receive comment + URL', 'Read the thread and code')][i]):
            if on:
                d.text(x, 790 + 57 * j, line, 41, color, align='center')


def adapters(d, t):
    d.text(105, 227, 'Choose your coding agent.', 84, WHITE, True)
    d.text(110, 339, 'Adapters keep their model defaults unless you configure or request one.', 43, MUTED)
    for i, name in enumerate(['Codex', 'Pi RPC', 'Claude Code', 'Kimi', 'Antigravity CLI', 'Custom CLI']):
        x, y = 110 + i % 3 * 573, 434 + i // 3 * 120
        picked = i == 0 and t > 1.7
        d.rect(x, y, 543, 101, IRIS if picked else PANEL, 22, IRIS if picked else EDGE)
        d.text(x + 40, y + 51, name, 43, INK if picked else WHITE, True)
        if picked:
            d.check(x + 483, y + 51, INK)
    d.panel(110, 714, 1690, 184)
    d.text(164, 764, 'ONE LINE  /  USE YOUR EXACT MODEL ID', 27, MUTED, True, True)
    d.type(164, 838, '@agent --agent=codex --model=<id> --effort=high Fix shipping.', t - .85, 3.8, 41, LIME)


def patch(d, t):
    d.text(105, 226, 'Steer the run while it’s working.', 83, WHITE, True)
    d.panel(110, 362, 942, 457)
    d.text(170, 432, 'shipping.py', 39, MUTED, True, True)
    d.line([(170, 496), (994, 496)], EDGE)
    d.text(165, 562, '  def ships_free(total):', 48, WHITE, mono=True)
    d.text(165, 649, '-     return total > 50', 48, PEACH, mono=True)
    d.type(165, 740, '+     return total >= 50', t - .65, 1.2, 48, LIME)
    message(d, 362, 'You', IRIS, '@agent Test $50.01 too.', t - 1.9, 1100, 700)
    for i, price in enumerate(['$50.00', '$50.01']):
        when = (1.8, 4.25)[i]
        if t > when:
            y = 653 + i * 92
            d.text(1143, y, price, 47, WHITE, mono=True)
            if t > when + .9:
                d.check(1530, y)
                d.text(1580, y, 'PASS', 47, LIME, True, True)
            else:
                d.text(1510, y, 'Running…', 41, MUTED)
    d.text(110, 909, 'Supported adapters take live follow-ups. Others queue the next turn.', 43, MUTED)


def linked(d, t):
    caption(d, 'Keep the', 'same thread.', 'The agent pushes its fix and',
            'replies on the issue. A linked PR', 'can resume the session and',
            'the choices you made earlier.', accent=AQUA)
    d.wire(route(1020, 310, 1620, 495), ease(t, .5, 1.6), AQUA, 6)
    for x, y, name, color in [(890, 306, 'Issue #42', IRIS), (1380, 495, 'PR #43', LIME)]:
        d.rect(x, y - 69, 395, 138, color, 38)
        d.text(x + 197, y, name, 55, INK, True, align='center')
    if t >= 2:
        d.text(1578, 624, 'Fixes #42', 38, MUTED, mono=True, align='center')
    message(d, 690, 'Agent', AQUA, 'Shipping fixed. Two tests pass.', t - 2.45)


def review(d, t):
    caption(d, 'Give the PR', 'a second look.', 'A separate reviewer can ask',
            'for changes. The author', 'pushes an update and asks',
            'for another review.', accent=IRIS)
    message(d, 194, 'Agent', AQUA, '@reviewer Check PR #43.', t)
    message(d, 443, 'Reviewer', IRIS, '@agent Add a $49.99 test.', t - 2.1)
    message(d, 692, 'Agent', AQUA, '@reviewer Updated. 3 tests pass.', t - 4.4)


def scheduling(d, t):
    d.text(105, 229, 'Different issues can run in parallel.', 84, WHITE, True)
    d.text(110, 334, 'One active run per conversation. The worker limit caps total concurrency.', 44, MUTED)
    d.panel(110, 430, 1695, 441)
    for i, (name, color, start, end) in enumerate([
        ('#42   Checkout', LIME, 0, 4), ('#71   Docs', AQUA, 0, 7.5), ('#85   Export', IRIS, 4, 7),
    ]):
        y = 517 + i * 130
        d.text(168, y, name, 44, WHITE, True)
        d.rect(604, y - 12, 768, 24, '273F42')
        p = ease(t, start, end - start)
        if p:
            d.rect(604, y - 12, p * 768, 24, color)
            d.glow(604 + p * 768, y, 50, color, .34)
        status = 'Queued' if t < start else 'Idle' if t >= end else 'Running'
        d.text(1729, y, status, 40, MUTED if not p else color, True, True, 'right')
    d.text(110, 936, 'Sessions and queued work persist on disk.', 40, MUTED)


def capacity(d, t):
    caption(d, 'When quota', 'runs out…', 'Eligible tasks can retry on',
            'another adapter. A pinned', 'model stays on its adapter.', accent=PEACH)
    d.wire(route(1010, 340, 1610, 692), ease(t, 2.35, 1.75), PEACH, 5)
    for i, (name, state, color) in enumerate([('Codex', 'Quota reached', PEACH),
                                            ('Pi RPC', 'Retry in progress', LIME)]):
        x, y = 905 + 181 * i, 209 + 371 * i
        d.panel(x, y, 700, 246)
        d.text(x + 56, y + 76, name, 57, WHITE, True)
        active = t >= (.8, 3.55)[i]
        d.dot(x + 73, y + 171, 11, color if active else MUTED)
        d.text(x + 108, y + 171, state if active else ('Working', 'Available')[i], 43, color)
    d.text(905, 901, 'Fallback leaves saved choices intact.', 42, MUTED)


def triggers(d, t):
    d.text(105, 225, 'Let Forgejo flag the next task.', 83, WHITE, True)
    d.text(110, 334, 'Opt in with signed webhooks and allowlists for repositories and PR authors.', 42, MUTED)
    for i, (label, icon, color) in enumerate([('Actions failure', '×', PEACH), ('PR conflict', '!', IRIS)]):
        y = 531 + i * 229
        d.wire(route(670, y, 1370, 645), ease(t, 1 + i * 1.6, 1.8), color, 5)
        d.panel(110, y - 85, 612, 170)
        d.dot(206, y, 43, color)
        d.text(206, y, icon, 64, INK, True, align='center')
        d.text(290, y, label, 49, WHITE, True)
    d.glow(1480, 645, 345, LIME, .2)
    d.rect(1195, 513, 592, 264, LIME, 51)
    d.text(1491, 605, 'Resume work', 54, INK, True, align='center')
    d.text(1491, 693, 'on the same thread', 42, INK, align='center')


def screen(d, image, path, zoom=1, left=0, top=0):
    """Pan across a two-times-resolution capture, using CSS pixel coordinates."""
    x, y, w, h = 794, 233, 1022, 657
    d.panel(x, y - 79, w, h + 79)
    for i, color in enumerate((PEACH, IRIS, LIME)):
        d.dot(x + 51 + 33 * i, y - 39, 9, color)
    d.text(x + 179, y - 39, path, 30, MUTED, mono=True)
    d.save()
    d.rounded(x, y, w, h, 21)
    d.clip()
    d.translate(x, y)
    scale = w / image.get_width() * zoom
    d.scale(scale, scale)
    d.set_source_surface(image, -2 * left, -2 * top)
    d.paint()
    d.restore()


def monitor(d, t, screens):
    caption(d, 'Watch', 'a live run.', 'Search by issue URL.', 'Open a thread for live',
            'updates and run history.', accent=AQUA)
    if t < 4:
        m = ease(t, 1.25, 1.2)
        screen(d, screens['status'], '/status', 1 + .96 * m, 8 * m, 281 * m)
        if t > 2.5:
            x, y = 1422, 573
            d.dot(x, y, 49 - 15 * cos((t - 2.5) * tau), AQUA, .37)
            d.line([(x, y), (x + 35, y + 40)], INK, 10)
            d.line([(x, y + 32), (x, y), (x + 30, y + 6)], INK, 9)
    else:
        m = ease(t, 4.45, 1.4)
        screen(d, screens['details'], '/status/details', 1 + .83 * m, 22 * m, 302 * m)
    d.text(110, 834, '/status.json', 37, AQUA, mono=True)


def stats(d, t, screens):
    d.text(105, 253, 'See cache hits.', 80, WHITE, True)
    d.text(110, 353, 'Compare token usage by', 44, MUTED)
    d.text(110, 411, 'model, repo or thread.', 44, MUTED)
    m = ease(t, .55, 2.6)
    screen(d, screens['statistics'], '/statistics')
    d.rect(1548, 416, 233, 101, AQUA, 18, alpha=.35 * m)
    d.dot(395, 687, 172, PANEL)
    d.set_line_width(22)
    d.set_line_cap(cairo.LINE_CAP_ROUND)
    for frac, color in [(1, EDGE), (.75 * m, LIME)]:
        d.arc(395, 687, 161, -pi / 2, tau * frac - pi / 2)
        d.ink(color)
        d.stroke()
    d.text(395, 664, f'{round(75 * m)}%', 86, LIME, True, align='center')
    d.text(395, 747, 'cache hit', 34, WHITE, align='center')


def admin(d, t, screens):
    caption(d, 'Manage', 'capacity.', 'Rank fallback agents,', 'reset a cooldown or stop',
            'a running thread.', accent=PEACH)
    m = ease(t, 1.65, 1.8)
    screen(d, screens['admin'], '/admin', top=152 * m)
    if t >= 3.5:
        d.rect(1394, 498, 260, 253, AQUA, alpha=.32 * ease(t, 3.5))
    if t >= 5.2:
        d.rect(1124, 613, 200, 70, PEACH, alpha=.42 * ease(t, 5.2))


def roles(d, t):
    d.text(105, 221, 'Give each account a role.', 84, WHITE, True)
    d.text(110, 330, 'Agents use separate Linux accounts, credentials, workspaces and sessions.', 43, MUTED)
    for i, (role, title, action, color) in enumerate([
        ('Default', 'Implement', 'Push a fix', AQUA), ('Reviewer', 'Review', 'Check each update', IRIS),
        ('Human', 'Unblock', 'Grant access', PEACH),
    ]):
        x = 110 + i * 575
        y = 445 + 56 * (1 - ease(t, .15 + .35 * i))
        d.panel(x, y, 535, 335)
        d.rect(x + 41, y + 45, 72, 72, color, 21)
        d.text(x + 77, y + 79, ('>_', '✓', '@')[i], 39, INK, True, True, 'center')
        d.text(x + 144, y + 81, role, 41, color, True)
        d.text(x + 41, y + 187, title, 64, WHITE, True)
        d.text(x + 41, y + 271, action, 42, MUTED)
    d.text(110, 885, 'Read prompts in Roles. Set agent, model and effort per user or repo in Admin.', 41, MUTED)


def alerts(d, t):
    caption(d, 'Ask for help', 'when needed.', 'Web Push can reach a phone',
            'or browser. An optional pet', 'alert links back to the thread.', accent=PEACH)
    # Draw the notification and a small pixel cat that blinks and waves its tail.
    d.rect(1098, 173, 492, 726, '061314', 74, EDGE)
    d.rect(1113, 188, 462, 696, gradient((1113, 188), (1580, 884), '1A4753', '524E79', 'B3898F'), 62)
    d.rect(1280, 203, 128, 29, INK)
    d.text(1344, 333, '10:42', 100, WHITE, True, align='center')
    if t >= .85:
        y = 446 - 64 * ease(t, .85, .5)
        d.panel(927, y, 832, 224, 'F5F7F2')
        d.text(976, y + 62, 'forge-bot   /   PR #43', 37, '266458', True, True)
        d.text(976, y + 149, 'Please grant staging access.', 50, INK, True)
    if t < 3.2:
        return
    y = 683 + 31 * (1 - ease(t, 3.2, .5))
    d.rect(941, y, 584, 119, PEACH, 39)
    d.text(1233, y + 59, 'Open comment  ↗', 43, INK, True, True, 'center')
    d.save()
    d.translate(1540, y - 7 + 6 * sin(t * 4))
    d.scale(14, 14)
    d.line([(10, 10), (14, 10), (14, 7), (15 + sin(t * 5), 5)], LIME, 1.5)
    for row, pixels in enumerate(['##       ##', '###     ###', '###########', '###########',
                                  '##o#####o##', '###########', '#####o#####', ' ######### ',
                                  '  ######## ', '  #########', '  #########', '  ##     ##']):
        for column, pixel in enumerate(pixels):
            if pixel != ' ':
                closed = row == 4 and 5.1 <= t < 5.35
                d.rect(column, row, 1, 1, INK if pixel == 'o' and not closed else LIME, 0)
    d.restore()


def emacs(d, t):
    caption(d, 'Stay inside', 'Emacs.', 'Open status, statistics or',
            'your inbox. Complete agent', 'names and options in a', 'Forge post with M-TAB.', accent=IRIS)
    d.panel(902, 207, 895, 630, '171E30')
    d.text(960, 286, 'M-x forge-bot', 46, IRIS, True, True)
    d.line([(964, 353), (1732, 353)], EDGE)
    d.text(960, 431, 's Status    S Statistics', 43, WHITE, mono=True)
    d.text(960, 523, 'n Inbox     a Admin', 43, WHITE, mono=True)
    d.text(960, 622, 'Forge  /  New comment', 36, MUTED, mono=True)
    if t < 3.8:
        d.type(960, 719, '@agent --agent=c', t - 1.5, 1.55, 43, LIME)
    else:
        d.text(960, 719, '@agent --agent=codex', 43, LIME, mono=True)
    if 2.8 < t < 4.15:
        d.rect(1507, 615, 213, 68, IRIS, 15)
        d.text(1614, 649, 'M-TAB', 36, INK, True, True, 'center')


def deploy(d, t):
    caption(d, 'Self-host', 'on Linux.', 'Set up trusted repositories,',
            'agent accounts and CLI', 'credentials. Configure the', 'cgroup v2 service.', accent=AQUA)
    d.panel(910, 215, 882, 655)
    d.text(967, 306, 'Deployment guide', 50, AQUA, True)
    d.line([(967, 376), (1733, 376)], EDGE)
    for i, (label, command) in enumerate([('Configure', 'forge-bot.toml'),
                                           ('Validate', 'cargo run -- check'),
                                           ('Connect', 'Signed webhook or polling')]):
        y = 460 + i * 128
        d.text(967, y, label, 35, MUTED)
        d.type(967, y + 54, command, t - .5 - 1.45 * i, 1.1, 42, WHITE)
        if t > 1.6 + 1.45 * i:
            d.check(1701, y)
