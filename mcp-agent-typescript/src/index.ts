// src/index.ts
import {
  fetchDataContext,
  queryCustomData,
  type DataRecord,
  type QueryMetadata,
} from './services/queryServiceClient.js';
import type { DataContext } from './services/promptBuilder.js';
import { parseNaturalLanguageQuery } from './services/nlpService.js';
import { safeForTerminal, type StructuredQuery } from './services/queryValidator.js';
import { env, insecureTransportWarning } from './config/env.js';
import * as readline from 'node:readline/promises';
import { stdin as input, stdout as output } from 'node:process';
import { table } from 'table';
import chalk from 'chalk';

// Create interface for command line input
// Created in main(), after start-up work, so piped input isn't consumed early.
let rl: readline.Interface;

// ANSI color codes for consistent styling
const colors = {
  info: (text: string) => chalk.blue(text),
  success: (text: string) => chalk.green(text),
  warning: (text: string) => chalk.yellow(text),
  error: (text: string) => chalk.red(text),
  highlight: (text: string) => chalk.cyan.bold(text),
  muted: (text: string) => chalk.gray(text),
  title: (text: string) => chalk.cyan.underline(text),
  blue: (text: string) => chalk.blue(text)
};

/**
 * Formats a data record into a display-friendly string
 */
function formatRecord(record: DataRecord): Record<string, unknown> {
  return {
    ID: record.id,
    Name: record.name,
    Department: record.department,
    Role: record.role || 'N/A',
    'Project Hours': record.project_hours,
    'Join Date': record.join_date ? new Date(record.join_date).toLocaleDateString() : 'N/A',
    Status: record.status ? record.status.charAt(0).toUpperCase() + record.status.slice(1) : 'Unknown'
  };
}

/**
 * Displays query results in a formatted table
 */
function displayResults(records: DataRecord[], metadata?: QueryMetadata) {
  if (records.length === 0) {
    console.log(colors.warning('\nNo matching records found.'));
    return;
  }

  // Format all records
  const formattedRecords = records.map(formatRecord);
  
  // Get all unique keys from all records
  const allKeys = new Set<string>();
  formattedRecords.forEach(record => {
    Object.keys(record).forEach(key => allKeys.add(key));
  });
  
  // Convert to array and sort for consistent column order
  const headers = Array.from(allKeys).sort();
  
  // Prepare data for the table
  const tableData = [
    headers.map(h => colors.highlight(h)), // Header row
    ...formattedRecords.map(record => 
      headers.map(header => {
        // Data comes from the server: strip control characters so a value
        // can't inject terminal escape sequences.
        return safeForTerminal(record[header] ?? 'N/A');
      })
    )
  ];
  
  // Generate and display the table
  const tableConfig = {
    border: {
      topBody: '─',
      topJoin: '┬',
      topLeft: '┌',
      topRight: '┐',
      bottomBody: '─',
      bottomJoin: '┴',
      bottomLeft: '└',
      bottomRight: '┘',
      bodyLeft: '│',
      bodyRight: '│',
      bodyJoin: '│',
      joinBody: '─',
      joinLeft: '├',
      joinRight: '┤',
      joinJoin: '┼'
    },
    columns: headers.map(() => ({
      alignment: 'left' as const, // Ensure type is 'left' | 'center' | 'right'
      wrapWord: true,
      paddingLeft: 1,
      paddingRight: 1
    }))
  };
  
  console.log('\n' + table(tableData, tableConfig));
  
  const total = metadata?.total_matches;
  if (typeof total === 'number' && total > records.length) {
    console.log(colors.muted(`\nShowing ${records.length} of ${total} matching records`));
  } else {
    console.log(colors.muted(`\nFound ${records.length} records`));
  }
}

/**
 * Processes a natural language query and displays the results
 */
// State for paging through the last result set.
let dataContext: DataContext | undefined;
let lastQuery: StructuredQuery | undefined;
let lastMetadata: QueryMetadata | undefined;

async function runStructuredQuery(structured: StructuredQuery) {
  console.log(colors.info('🚀 Executing query...'));
  const startTime = Date.now();
  const result = await queryCustomData(structured);
  const queryTime = Date.now() - startTime;

  if (!result.success) {
    console.error(colors.error(`❌ Error: ${result.error.error}`));
    if (result.error.details && env.debug) {
      console.error(colors.muted('Details:'), safeForTerminal(result.error.details));
    }
    return;
  }

  lastQuery = structured;
  lastMetadata = result.metadata;
  console.log(colors.success(`\n✅ Query completed in ${queryTime}ms`));
  displayResults(result.data, result.metadata);
  if (result.metadata?.has_more) {
    console.log(colors.muted(`Type ${colors.highlight('next')} to see more.`));
  }
}

/** Fetch the next page of the last query. */
async function showNextPage() {
  if (!lastQuery || !lastMetadata?.has_more) {
    console.log(colors.warning('\nThere are no more results to show.'));
    return;
  }
  const offset = (lastQuery.offset ?? 0) + (lastMetadata.returned ?? lastQuery.limit);
  try {
    await runStructuredQuery({ ...lastQuery, offset });
  } catch (error) {
    console.error(colors.error('❌ Error:'), error instanceof Error ? error.message : 'Unknown error');
  }
}

async function processQuery(query: string) {
  console.log(`\n${colors.info('📝')} Processing query: ${colors.highlight(`"${safeForTerminal(query)}"`)}`);
  
  try {
    // First, parse the natural language query
    console.log(colors.info('🤖 Converting to structured query...'));
    const structured = await parseNaturalLanguageQuery(query, dataContext);

    // Show the structured query so the user can see how it was understood
    console.log(colors.muted('🔍 Generated query structure:'), JSON.stringify(structured));

    await runStructuredQuery(structured);

  } catch (error) {
    console.error(colors.error('❌ Error processing query:'), 
      error instanceof Error ? error.message : 'Unknown error');
    if (env.debug) {
      console.error(colors.muted('Stack trace:'), error);
    }
  }
}

/**
 * Displays help information
 */
function showHelp() {
  console.log(`
${colors.title('Natural Language Query Help')}
`);
  console.log('Enter queries in natural language, such as:');
  console.log(`  • ${colors.highlight('Show me all employees in Engineering')}`);
  console.log(`  • ${colors.highlight('Find people with more than 30 project hours')}`);
  console.log(`  • ${colors.highlight('List all active employees in Sales')}`);
  console.log(`  • ${colors.highlight('Show the top 5 employees by project hours')}`);
  console.log(`  • ${colors.highlight('Find people who joined after 2023')}`);
  console.log(`\nCommands:`);
  console.log(`  ${colors.highlight('help')} - Show this help`);
  console.log(`  ${colors.highlight('next')} - Show the next page of the last results`);
  console.log(`  ${colors.highlight('exit')} - Exit the application\n`);
}

/**
 * Main application entry point
 */
async function main() {
  // Clear screen and display welcome message
  console.clear();
  console.log(colors.title('\n🤖 Natural Language Query Interface'));
  console.log(colors.muted('  Type your query or \'help\' for assistance\n'));
  const warning = insecureTransportWarning();
  if (warning) console.log(colors.warning(`⚠️  ${warning}\n`));

  // Known departments, roles and dates help the model map words to real values.
  dataContext = await fetchDataContext();
  if (!dataContext) {
    console.log(colors.muted('  (Could not load data hints from the server; queries still work.)\n'));
  }

  rl = readline.createInterface({ input, output, prompt: chalk.blue('> ') });
  
  // Start the REPL loop
  const askQuestion = async () => {
    try {
      const query = (await rl.question(colors.blue('> '))).trim();
      
      // Handle commands
      if (query.toLowerCase() === 'exit') {
        console.log(colors.success("\n👋 Goodbye!"));
        rl.close();
        return;
      }
      
      if (query.toLowerCase() === 'help' || query === '?') {
        showHelp();
      } else if (['next', 'more'].includes(query.toLowerCase())) {
        await showNextPage();
      } else if (query) {
        await processQuery(query);
      }
      
      // Ask the next question
      await askQuestion();
      
    } catch (error) {
      // Handle readline errors
      if (error !== 'close') {
        console.error(colors.error('\nError in readline:'), error);
      }
    }
  };
  
  // Start the first question
  await askQuestion();
}

// Handle process termination
process.on('SIGINT', () => {
  console.log(colors.success("\n👋 Goodbye!"));
  process.exit(0);
});

// Start the application
main().catch(error => {
  console.error(colors.error('Fatal error:'), error);
  console.error("Unhandled error in main execution:", error);
  process.exit(1);
});