// На стартовой странице mnemo ui для ya-mnemo: agent-browser eval --stdin < eval/ui-navigation.js
// В .mnemo/search-honesty.md слово «причины» встречается в списке раньше заголовка.
(async () => {
    const item = visible.find(d => d.key === '.mnemo/search-honesty.md');
    if (!item) throw Error('Откройте банк ya-mnemo и сбросьте фильтры');
    await selectDoc(item);
    view('outline');
    const box = document.getElementById('outline');
    await new Promise((resolve, reject) => {
        const observer = new MutationObserver(() => {
            observer.disconnect();
            clearTimeout(timeout);
            resolve();
        });
        const timeout = setTimeout(() => {
            observer.disconnect();
            reject(Error('Оглавление не загрузилось за 10 с'));
        }, 10000);
        observer.observe(box, { childList: true });
    });
    const section = [...box.querySelectorAll('button')].find(b => b.querySelector('b')?.textContent === 'Причины');
    if (!section) throw Error('Оглавление не содержит раздел «Причины»');
    section.click();
    const target = document.querySelector('.prose .located');
    if (target?.tagName !== 'H2' || target.textContent !== 'Причины') {
        throw Error(`Ожидался заголовок «Причины», получено: ${target?.outerHTML.slice(0, 160)}`);
    }
    return 'OK: оглавление → h2 «Причины»';
})();
