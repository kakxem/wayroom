"""Integration test with English Nautilus, AT-SPI2 and a disposable session."""
import json
import subprocess
import tempfile
import uuid
from pathlib import Path

session = 'ax-' + uuid.uuid4().hex[:12]
binary = str(Path(__file__).resolve().parents[1] / 'target/release/wayroom')


def run(*args, fail=False):
    p = subprocess.run([binary, '--session', session, *map(str, args)],
                       capture_output=True, text=True, timeout=15)
    assert (p.returncode != 0) == fail, (args, p.stdout, p.stderr)
    return p.stderr if fail else json.loads(p.stdout)


def ref(window, name):
    return next(e['ref'] for e in run('observe', window)['elements'] if e['name'] == name)


with tempfile.TemporaryDirectory() as tmp:
    try:
        for folder in ['Documents', 'Pictures']:
            path = Path(tmp, folder)
            path.mkdir()
            if folder == 'Documents':
                (path / 'proof.txt').write_text('Wayroom')
            run('spawn', '--env', 'LC_ALL=C', '--', 'nautilus', '--new-window', path)
            run('wait', '--title', folder)
        run('wait-for', 1, '--text', 'Main Menu')
        menu = ref(1, 'Main Menu')
        assert 'stale' in run('click', 2, '--ref', menu, fail=True)
        run('act', 1, json.dumps([
            dict(action='click', ref=menu),
            dict(action='wait_for', popup_count=1),
            dict(action='expect', popup_count=1),
            dict(action='key', key='Escape'),
            dict(action='wait_for', popup_count=0),
        ]))
        run('wait-for', 1, '--text', 'proof.txt')
        files = run('observe', 1, '--text', 'proof.', '--role', 'cell')['elements']
        # Grid views can expose multiple accessible cells at the same click target.
        # Nautilus can append the file type to the accessible name.
        names = ('proof.txt', 'proof.txt. File')
        assert files and all(f['name'] in names and f['enabled'] for f in files), files
        assert len({tuple(f['rect']) for f in files}) == 1, files
        run('click', 1, '--ref', files[0]['ref'], '--button', 'right')
        run('act', 1, json.dumps([dict(action='wait_for', name='Copy', role='menu item')]))
        copy = run('observe', 1, '--name', 'Copy', '--enabled', 'true')['elements']
        assert len(copy) == 1 and copy[0]['role'] == 'menu item', copy
        run('click', 1, '--ref', copy[0]['ref'])
        run('act', 1, json.dumps([dict(action='wait_for', popup_count=0)]))
        assert not run('observe', 1, '--name', 'Copy')['elements']
        assert 'stale' in run('click', 1, '--ref', copy[0]['ref'], fail=True)
        run('click', 2, 500, 300, '--button', 'right')
        run('act', 2, json.dumps([dict(action='wait_for', name='Paste', enabled=True)]))
        run('click', 2, '--ref', ref(2, 'Paste'))
        run('wait-for', 2, '--text', 'proof.txt')
        assert Path(tmp, 'Pictures', 'proof.txt').read_text() == 'Wayroom'
        run('click', 1, '--ref', ref(1, 'Search Current Folder'))
        run('wait-for', 1, '--text', 'Filter Search Results')
        assert 'condition not met' in run('wait-for', 2, '--text', 'Filter Search Results',
                                          '--timeout-ms', 250, fail=True)
        print('PASS: references, two windows, popup, search and timeout')
    finally:
        subprocess.run([binary, 'session', 'stop', session], check=True)
