(() => {
    const clock = new Intl.DateTimeFormat(undefined, {
        hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23',
    });
    for (const time of document.querySelectorAll('.live-output time')) {
        time.textContent = clock.format(new Date(time.dateTime));
    }
})();
