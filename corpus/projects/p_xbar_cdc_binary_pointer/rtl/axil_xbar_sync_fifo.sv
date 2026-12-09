// Parameterized single-clock synchronous FIFO with async active-low reset.
// Uses explicit FF storage array for clean 4-state reset and tool portability.

module axil_xbar_sync_fifo #(
    parameter integer WIDTH = 8,
    parameter integer DEPTH = 8
) (
    input  logic             clk,
    input  logic             rst_n,
    input  logic             push,
    input  logic [WIDTH-1:0] push_data,
    output logic             full,
    input  logic             pop,
    output logic             empty,
    output logic [WIDTH-1:0] pop_data
);
    localparam integer ADDR_W = $clog2(DEPTH);

    logic [ADDR_W:0]  wr_ptr_q;
    logic [ADDR_W:0]  rd_ptr_q;
    logic [WIDTH-1:0] mem_q [0:DEPTH-1];

    assign empty    = (wr_ptr_q == rd_ptr_q);
    assign full     = (wr_ptr_q[ADDR_W] != rd_ptr_q[ADDR_W]) &&
                      (wr_ptr_q[ADDR_W-1:0] == rd_ptr_q[ADDR_W-1:0]);
    assign pop_data = mem_q[rd_ptr_q[ADDR_W-1:0]];

    wire do_push = push && !full;
    wire do_pop  = pop  && !empty;

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            wr_ptr_q <= {(ADDR_W + 1){1'b0}};
            rd_ptr_q <= {(ADDR_W + 1){1'b0}};
        end else begin
            if (do_push) begin
                wr_ptr_q <= wr_ptr_q + {{ADDR_W{1'b0}}, 1'b1};
            end
            if (do_pop) begin
                rd_ptr_q <= rd_ptr_q + {{ADDR_W{1'b0}}, 1'b1};
            end
        end
    end

    genvar g;
    generate
        for (g = 0; g < DEPTH; g = g + 1) begin : gen_mem
            always_ff @(posedge clk or negedge rst_n) begin
                if (!rst_n) begin
                    mem_q[g] <= {WIDTH{1'b0}};
                end else if (do_push && (wr_ptr_q[ADDR_W-1:0] == g[ADDR_W-1:0])) begin
                    mem_q[g] <= push_data;
                end
            end
        end
    endgenerate

endmodule
