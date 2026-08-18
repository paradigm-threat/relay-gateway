/**
 * RVP Matrix Hook — Relay-native flat matrix with voting and progressive disclosure
 * 
 * Architecture:
 * - Data: Fetch profiles.json (repo-backed, vote-enabled)
 * - Y-Axis: Group profiles by city (category grouping)
 * - X-Axis: Sort profiles left-to-right by votes (descending)
 * - Z-Axis (depth): Progressive disclosure via click-to-expand cards
 * - Voting: POST /api/vote to update profile votes
 * - Waterline: 10% of global total votes (visibility threshold)
 */

import React, { useState, useEffect } from 'react';

// ─────────────────────────────────────────────────────────────────────────
// Types and Constants
// ─────────────────────────────────────────────────────────────────────────

const WATERLINE_THRESHOLD = 0.10; // 10% of global total

// ─────────────────────────────────────────────────────────────────────────
// Data Loading
// ─────────────────────────────────────────────────────────────────────────

async function fetchProfiles() {
  try {
    const response = await fetch('/profiles.json');
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const data = await response.json();
    return data.profiles || [];
  } catch (error) {
    console.error('[rvp-matrix] Failed to fetch profiles:', error);
    return [];
  }
}

// ─────────────────────────────────────────────────────────────────────────
// Matrix Building Logic
// ─────────────────────────────────────────────────────────────────────────

function buildMatrix(profiles) {
  // Calculate global vote total for waterline
  const globalTotal = profiles.reduce((sum, p) => sum + (p.votes || 0), 0);
  const waterlineVotes = globalTotal * WATERLINE_THRESHOLD;

  // Group profiles by city (Y-axis rows)
  const cityMap = new Map();
  profiles.forEach((profile) => {
    const city = profile.city || 'Unknown';
    if (!cityMap.has(city)) {
      cityMap.set(city, []);
    }
    cityMap.get(city).push(profile);
  });

  // Build rows sorted by total votes descending
  const rows = Array.from(cityMap.entries())
    .map(([city, candidates]) => {
      // Sort candidates within row by votes descending
      const sorted = candidates.sort((a, b) => (b.votes || 0) - (a.votes || 0));
      const totalVotes = sorted.reduce((sum, c) => sum + (c.votes || 0), 0);
      
      return {
        city,
        candidates: sorted,
        totalVotes,
        belowWaterline: sorted.filter((c) => (c.votes || 0) < waterlineVotes),
        aboveWaterline: sorted.filter((c) => (c.votes || 0) >= waterlineVotes),
      };
    })
    .sort((a, b) => b.totalVotes - a.totalVotes);

  return { rows, globalTotal, waterlineVotes };
}

// ─────────────────────────────────────────────────────────────────────────
// Vote Action
// ─────────────────────────────────────────────────────────────────────────

async function submitVote(profileId, delta = 1) {
  try {
    const response = await fetch('/api/vote', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        profile_id: profileId,
        delta,
        file_path: 'profiles.json',
      }),
    });
    if (!response.ok) {
      const error = await response.json();
      throw new Error(error.error || `HTTP ${response.status}`);
    }
    return await response.json();
  } catch (error) {
    console.error('[rvp-matrix] Vote failed:', error);
    throw error;
  }
}

// ─────────────────────────────────────────────────────────────────────────
// UI Components
// ─────────────────────────────────────────────────────────────────────────

function ProfileCard({ profile, onVote, isExpanded, onToggleExpand }) {
  const voteCount = profile.votes || 0;
  
  return (
    <div
      className="rvp-card"
      onClick={() => onToggleExpand(profile.id)}
      style={{ cursor: 'pointer' }}
    >
      <div className="rvp-card-header">
        <h4 className="rvp-card-title">{profile.narrativeCell}</h4>
        <span className="rvp-card-votes">{voteCount} votes</span>
      </div>
      
      {isExpanded && (
        <div className="rvp-card-detail">
          <dl className="rvp-detail-list">
            <dt>ID</dt>
            <dd>{profile.userProxyId || profile.id}</dd>
            <dt>Age</dt>
            <dd>{profile.age}</dd>
            <dt>City</dt>
            <dd>{profile.city}</dd>
            <dt>Status</dt>
            <dd>{profile.relationshipStatus}</dd>
            <dt>Children</dt>
            <dd>{profile.children}</dd>
            <dt>Interest</dt>
            <dd>{profile.interest} ({profile.interestScore}/10)</dd>
          </dl>
          
          <button
            className="rvp-vote-button"
            onClick={(e) => {
              e.stopPropagation();
              onVote(profile.id);
            }}
          >
            👍 Vote ({voteCount})
          </button>
        </div>
      )}
    </div>
  );
}

function CityRow({ row, expandedIds, onToggleExpand, onVote, waterlineVotes }) {
  const { city, candidates, totalVotes, aboveWaterline, belowWaterline } = row;
  
  return (
    <div className="rvp-row">
      <div className="rvp-row-header">
        <h3 className="rvp-row-title">{city}</h3>
        <span className="rvp-row-stats">{candidates.length} profiles · {totalVotes} total votes</span>
      </div>
      
      <div className="rvp-row-cards">
        {/* Above waterline (visible) */}
        <div className="rvp-candidates-above">
          {aboveWaterline.map((card) => (
            <ProfileCard
              key={card.id}
              profile={card}
              isExpanded={expandedIds.has(card.id)}
              onToggleExpand={onToggleExpand}
              onVote={onVote}
            />
          ))}
        </div>
        
        {/* Below waterline (scrollable section) */}
        {belowWaterline.length > 0 && (
          <div className="rvp-waterline-section">
            <div className="rvp-waterline-label">Below 10% waterline</div>
            <div className="rvp-candidates-below">
              {belowWaterline.map((card) => (
                <ProfileCard
                  key={card.id}
                  profile={card}
                  isExpanded={expandedIds.has(card.id)}
                  onToggleExpand={onToggleExpand}
                  onVote={onVote}
                />
              ))}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

// ─────────────────────────────────────────────────────────────────────────
// Main Component
// ─────────────────────────────────────────────────────────────────────────

export default function RvpMatrixHook({ relayContext }) {
  const [profiles, setProfiles] = useState([]);
  const [matrix, setMatrix] = useState(null);
  const [expandedIds, setExpandedIds] = useState(new Set());
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(null);

  // Load profiles on mount
  useEffect(() => {
    (async () => {
      try {
        setLoading(true);
        const data = await fetchProfiles();
        setProfiles(data);
        setMatrix(buildMatrix(data));
      } catch (err) {
        setError(err.message);
      } finally {
        setLoading(false);
      }
    })();
  }, []);

  // Handle vote
  const handleVote = async (profileId) => {
    try {
      await submitVote(profileId, 1);
      // Refresh profiles after vote
      const updated = await fetchProfiles();
      setProfiles(updated);
      setMatrix(buildMatrix(updated));
    } catch (err) {
      setError(`Vote failed: ${err.message}`);
    }
  };

  // Toggle card expansion
  const handleToggleExpand = (profileId) => {
    const newSet = new Set(expandedIds);
    if (newSet.has(profileId)) {
      newSet.delete(profileId);
    } else {
      newSet.add(profileId);
    }
    setExpandedIds(newSet);
  };

  // Render
  if (loading) {
    return <div className="rvp-container">Loading profiles...</div>;
  }

  if (error) {
    return <div className="rvp-error">Error: {error}</div>;
  }

  if (!matrix || matrix.rows.length === 0) {
    return <div className="rvp-container">No profiles available.</div>;
  }

  return (
    <div className="rvp-matrix-wrapper">
      <header className="rvp-header">
        <h1>RVP Matrix</h1>
        <p className="rvp-stats">
          {profiles.length} profiles · {matrix.globalTotal} total votes
        </p>
      </header>

      <main className="rvp-matrix">
        {matrix.rows.map((row) => (
          <CityRow
            key={row.city}
            row={row}
            expandedIds={expandedIds}
            onToggleExpand={handleToggleExpand}
            onVote={handleVote}
            waterlineVotes={matrix.waterlineVotes}
          />
        ))}
      </main>

      <style>{`
        .rvp-matrix-wrapper {
          font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
          background: linear-gradient(135deg, #0f172a 0%, #1e293b 100%);
          color: #e2e8f0;
          padding: 2rem;
          min-height: 100vh;
        }

        .rvp-header {
          text-align: center;
          margin-bottom: 3rem;
        }

        .rvp-header h1 {
          font-size: 2.5rem;
          font-weight: 700;
          margin: 0 0 0.5rem 0;
          background: linear-gradient(135deg, #60a5fa, #a78bfa);
          -webkit-background-clip: text;
          -webkit-text-fill-color: transparent;
          background-clip: text;
        }

        .rvp-stats {
          font-size: 0.9rem;
          color: #94a3b8;
          margin: 0;
        }

        .rvp-matrix {
          max-width: 1400px;
          margin: 0 auto;
          display: flex;
          flex-direction: column;
          gap: 2rem;
        }

        .rvp-row {
          background: rgba(30, 41, 59, 0.5);
          border: 1px solid rgba(148, 163, 184, 0.2);
          border-radius: 8px;
          padding: 1.5rem;
          backdrop-filter: blur(10px);
        }

        .rvp-row-header {
          display: flex;
          justify-content: space-between;
          align-items: center;
          margin-bottom: 1.5rem;
          border-bottom: 2px solid rgba(96, 165, 250, 0.3);
          padding-bottom: 1rem;
        }

        .rvp-row-title {
          font-size: 1.5rem;
          font-weight: 600;
          margin: 0;
          color: #60a5fa;
        }

        .rvp-row-stats {
          font-size: 0.85rem;
          color: #94a3b8;
        }

        .rvp-row-cards {
          display: grid;
          grid-template-columns: repeat(auto-fill, minmax(300px, 1fr));
          gap: 1rem;
        }

        .rvp-card {
          background: rgba(15, 23, 42, 0.7);
          border: 1px solid rgba(148, 163, 184, 0.2);
          border-radius: 6px;
          padding: 1rem;
          transition: all 0.2s ease;
        }

        .rvp-card:hover {
          background: rgba(30, 41, 59, 0.9);
          border-color: rgba(96, 165, 250, 0.5);
          transform: translateY(-2px);
          box-shadow: 0 4px 12px rgba(96, 165, 250, 0.1);
        }

        .rvp-card-header {
          display: flex;
          justify-content: space-between;
          align-items: flex-start;
          gap: 0.5rem;
        }

        .rvp-card-title {
          font-size: 0.95rem;
          font-weight: 500;
          margin: 0;
          flex: 1;
          line-height: 1.4;
          color: #cbd5e1;
        }

        .rvp-card-votes {
          font-size: 0.8rem;
          font-weight: 600;
          color: #fbbf24;
          white-space: nowrap;
          background: rgba(251, 191, 36, 0.1);
          padding: 0.25rem 0.5rem;
          border-radius: 3px;
        }

        .rvp-card-detail {
          margin-top: 1rem;
          padding-top: 1rem;
          border-top: 1px solid rgba(148, 163, 184, 0.1);
        }

        .rvp-detail-list {
          display: grid;
          grid-template-columns: 1fr 1fr;
          gap: 0.75rem 1rem;
          margin: 0 0 1rem 0;
          font-size: 0.85rem;
        }

        .rvp-detail-list dt {
          color: #64748b;
          font-weight: 600;
        }

        .rvp-detail-list dd {
          margin: 0;
          color: #cbd5e1;
        }

        .rvp-vote-button {
          width: 100%;
          padding: 0.5rem;
          background: linear-gradient(135deg, #60a5fa, #3b82f6);
          color: white;
          border: none;
          border-radius: 4px;
          font-weight: 600;
          font-size: 0.9rem;
          cursor: pointer;
          transition: all 0.2s ease;
        }

        .rvp-vote-button:hover {
          transform: scale(1.02);
          box-shadow: 0 4px 12px rgba(96, 165, 250, 0.4);
        }

        .rvp-candidates-below {
          margin-top: 1rem;
          padding: 1rem;
          background: rgba(0, 0, 0, 0.2);
          border-radius: 4px;
          max-height: 300px;
          overflow-y: auto;
          display: grid;
          grid-template-columns: repeat(auto-fill, minmax(250px, 1fr));
          gap: 0.75rem;
        }

        .rvp-waterline-label {
          font-size: 0.8rem;
          font-weight: 600;
          color: #f87171;
          text-transform: uppercase;
          letter-spacing: 0.05em;
          margin-bottom: 0.5rem;
        }

        .rvp-error {
          background: rgba(239, 68, 68, 0.1);
          color: #fca5a5;
          padding: 1rem;
          border-radius: 6px;
          border: 1px solid rgba(239, 68, 68, 0.3);
          text-align: center;
        }

        @media (max-width: 768px) {
          .rvp-matrix-wrapper {
            padding: 1rem;
          }

          .rvp-row-cards {
            grid-template-columns: 1fr;
          }

          .rvp-header h1 {
            font-size: 1.75rem;
          }
        }
      `}</style>
    </div>
  );
}
