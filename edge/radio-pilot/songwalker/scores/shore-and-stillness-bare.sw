// Original Sleep study, A4 = 432 Hz.
track.beatsPerMinute = 60;
track.tuningPitch = 432;
song.endMode = 'release';
const floorVoice = Oscillator({type: 'sine', attack: 9, decay: 5, sustain: 0.74, release: 12});
floor(floorVoice);
const bodyVoice = Oscillator({type: 'sine', attack: 13, decay: 5, sustain: 0.74, release: 15});
body(bodyVoice);

track floor(voice) {
    track.instrument = voice;
    F2*18@102 102
}

track body(voice) {
    track.instrument = voice;
    C3*8@102 102
}
