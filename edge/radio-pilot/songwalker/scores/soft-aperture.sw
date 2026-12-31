// Soft Aperture. Original SongWalker sleep study.
track.beatsPerMinute = 48;
track.tuningPitch = 432;
song.endMode = 'release';

const floorVoice = Oscillator({type: 'sine', attack: 7, decay: 5, sustain: 0.70, release: 10});
const bodyVoice = Oscillator({type: 'triangle', attack: 9, decay: 5, sustain: 0.70, release: 11});
const stillVoice = Oscillator({type: 'sine', attack: 16, decay: 5, sustain: 0.70, release: 16});
floor(floorVoice);
body(bodyVoice);
still(stillVoice);

track floor(instrument) {
    track.instrument = instrument;
    B1*12@14 12
    G2*12@14 12
    D2*12@14 12
    A1*12@14 12
    B1*12@14 12
    D2*12@14 12
    G2*12@14 12
    A1*12@14 12
}

track body(instrument) {
    track.instrument = instrument;
    Gb3*7@13 12
    D4*7@13 12
    A3*7@13 12
    E4*7@13 12
    Gb3*7@13 12
    A3*7@13 12
    D4*7@13 12
    E4*7@13 12
}

track still(instrument) {
    track.instrument = instrument;
    B3*5@96 96
}
