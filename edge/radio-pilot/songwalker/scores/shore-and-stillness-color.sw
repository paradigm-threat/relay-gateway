// Original Sleep study, A4 = 432 Hz.
track.beatsPerMinute = 60;
track.tuningPitch = 432;
song.endMode = 'release';
const floorVoice = Oscillator({type: 'sine', attack: 9, decay: 5, sustain: 0.74, release: 12});
floor(floorVoice);
const bodyVoice = Oscillator({type: 'sine', attack: 13, decay: 5, sustain: 0.74, release: 15});
body(bodyVoice);
const airVoice = Oscillator({type: 'sine', attack: 15, decay: 5, sustain: 0.74, release: 12});
air(airVoice);
const colorVoice = Oscillator({type: 'sine', attack: 10, decay: 5, sustain: 0.74, release: 15});
color(colorVoice);

track floor(voice) {
    track.instrument = voice;
    F2*18@102 102
}

track body(voice) {
    track.instrument = voice;
    C3*8@102 102
}

track air(voice) {
    track.instrument = voice;
    12
    C4*5@49 56
    F4*5@28 34
}

track color(voice) {
    track.instrument = voice;
    31
    A3*2@29 34
    G3*2@32 37
}
