module b_rst_foreign_sync_reset_chain (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q, rst_from_a_n;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            src_q        <= 1'b0;
            rst_from_a_n <= 1'b0;
        end else begin
            src_q        <= d_in;
            rst_from_a_n <= 1'b1;
        end
    end

    logic sync1, sync2;
    always_ff @(posedge clk_b or negedge rst_from_a_n) begin
        if (!rst_from_a_n) begin sync1 <= 1'b0; sync2 <= 1'b0; end
        else               begin sync1 <= src_q; sync2 <= sync1; end
    end
    assign q_out = sync2;
endmodule
